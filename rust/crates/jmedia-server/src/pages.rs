//! Server-rendered page routes — port of `Controllers/NavigationController.java`
//! plus the generated login and change-password pages (`AuthController.java`,
//! `ChangePasswordController.java`).

use axum::extract::{RawQuery, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::http::decode_form_component;

async fn page(state: &AppState, rel: &str, label: &str) -> Response {
    let path = state.config.assets_dir.join("pages").join(rel);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            tracing::debug!("Serving page '{}' from {}", label, path.display());
            let mut resp = (StatusCode::OK, bytes).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp
        }
        Err(e) => {
            tracing::error!("Failed to read page {} ({}): {}", rel, path.display(), e);
            (StatusCode::NOT_FOUND, format!("Page not found: {label}")).into_response()
        }
    }
}

/// `GET /` — the site root is the music dock page.
pub async fn root(State(state): State<AppState>) -> Response {
    page(&state, "music-dock.html", "Music dock page (SPA)").await
}

/// `GET /music` and `/music/{*rest}` — the dock; its router opens the view.
pub async fn music_dock(State(state): State<AppState>) -> Response {
    page(&state, "music-dock.html", "Music dock page (SPA)").await
}

/// `GET /settings`, `/import`, `/video`, `/video/{*rest}`, `/video-test`, `/video-classic`,
/// `/music-classic` — the SPA shell.
pub async fn index_page(State(state): State<AppState>) -> Response {
    page(&state, "index.html", "JMedia SPA").await
}

/// `GET /setup`
pub async fn setup_page(State(state): State<AppState>) -> Response {
    page(&state, "setup.html", "Setup page").await
}

/// `GET /classic`
pub async fn classic_page(State(state): State<AppState>) -> Response {
    page(&state, "classic.html", "Classic page").await
}

/// `GET /music-classic/{*rest}` — 302 redirect to `/music/{rest}`.
pub async fn music_classic_redirect(
    axum::extract::Path(rest): axum::extract::Path<String>,
) -> Response {
    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(value) = HeaderValue::from_str(&format!("/music/{rest}")) {
        resp.headers_mut().insert(header::LOCATION, value);
    }
    resp
}

/// Port of `AuthController.sanitizeRedirect` + `htmlEscape`: only same-origin
/// relative paths starting with a single `/` are accepted; everything else
/// falls back to `/`.
fn sanitize_login_redirect(raw_query: Option<&str>) -> String {
    let mut target = "/".to_string();
    if let Some(query) = raw_query
        && let Some(mut raw) = query.strip_prefix("redirect=")
    {
        if let Some(amp) = raw.find('&') {
            raw = &raw[..amp];
        }
        let decoded = decode_form_component(raw);
        if decoded.starts_with('/') && !decoded.starts_with("//") && !decoded.starts_with("/\\") {
            target = decoded;
        }
    }
    html_escape(&target)
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

const LOGIN_PAGE_TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>JMedia - Login</title>
    <link rel="stylesheet" href="/css/bulma.min.css">
    <link rel="stylesheet" href="https://unpkg.com/primeicons@7.0.0/primeicons.css">
    <link rel="stylesheet" href="/css/jmedia-unified.css">
    <link rel="icon" type="image/x-icon" href="logo.png">
</head>
<body class="has-background-light">
    <div class="hero is-fullheight">
        <div class="hero-body">
            <div class="container">
                <div class="columns is-centered">
                    <div class="column is-one-third">
                        <div class="box">
                            <div class="has-text-centered mb-6">
                                <h1 class="title is-3">JMedia</h1>
                                <p class="subtitle is-6">Please sign in to continue</p>
                            </div>
                            
                            <form id="loginForm" onsubmit="handleLogin(event)">
                                <div class="field">
                                    <label class="label">Username</label>
                                    <div class="control has-icons-left">
                                        <input class="input" type="text" id="username" name="username" placeholder="Enter username" required>
                                        <span class="icon is-left">
                                            <i class="pi pi-user"></i>
                                        </span>
                                    </div>
                                </div>
                                
                                <div class="field">
                                    <label class="label">Password</label>
                                    <div class="control has-icons-left">
                                        <input class="input" type="password" id="password" name="password" placeholder="Enter password" required>
                                        <span class="icon is-left">
                                            <i class="pi pi-lock"></i>
                                        </span>
                                    </div>
                                </div>
                                
                                <div class="field">
                                    <div class="control">
                                        <button class="button is-primary is-fullwidth" type="submit" id="loginButton">
                                            <span class="icon"><i class="pi pi-sign-in"></i></span>
                                            <span>Sign In</span>
                                        </button>
                                    </div>
                                </div>
                                
                                <div id="errorMessage" class="notification is-danger is-hidden mt-4"></div>
                                <div id="successMessage" class="notification is-success is-hidden mt-4"></div>
                            </form>
                            
                            <input type="hidden" id="redirectUrl" value="__REDIRECT_URL__">
                        </div>
                    </div>
                </div>
            </div>
        </div>
    </div>
    
    <script>
        function handleLogin(event) {
            event.preventDefault();
            
            const username = document.getElementById('username').value;
            const password = document.getElementById('password').value;
            const redirectUrl = document.getElementById('redirectUrl').value;
            const loginButton = document.getElementById('loginButton');
            const errorMessage = document.getElementById('errorMessage');
            const successMessage = document.getElementById('successMessage');
            
            // Hide previous messages
            errorMessage.classList.add('is-hidden');
            successMessage.classList.add('is-hidden');
            
            // Show loading state
            loginButton.disabled = true;
            loginButton.innerHTML = '<span class="icon"><i class="pi pi-spinner pi-spin"></i></span><span>Signing in...</span>';
            
            const loginData = {
                username: username,
                password: password,
                redirectUrl: redirectUrl
            };
            
            fetch('/api/auth/login', {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json'
                },
                body: JSON.stringify(loginData)
            })
            .then(response => response.json())
            .then(data => {
                if (!data.error) {
                    successMessage.textContent = 'Login successful! Redirecting...';
                    successMessage.classList.remove('is-hidden');
                    
                    // A bootstrap password must be replaced before anything else
                    let targetUrl = redirectUrl;
                    if (data.data && data.data.mustChangePassword) {
                        targetUrl = '/change-password.html';
                    } else if (data.data && data.data.needsSetup) {
                        targetUrl = '/setup';
                    }
                    
                    setTimeout(() => {
                        window.location.href = targetUrl;
                    }, 1000);
                } else {
                    errorMessage.textContent = data.error || 'Login failed';
                    errorMessage.classList.remove('is-hidden');
                }
            })
            .catch(error => {
                console.error('Login error:', error);
                errorMessage.textContent = 'An error occurred during login';
                errorMessage.classList.remove('is-hidden');
            })
            .finally(() => {
                loginButton.disabled = false;
                loginButton.innerHTML = '<span class="icon"><i class="pi pi-sign-in"></i></span><span>Sign In</span>';
            });
        }
        
        // Auto-focus username field on load
        document.addEventListener('DOMContentLoaded', function() {
            document.getElementById('username').focus();
        });
    </script>
</body>
</html>"##;

const CHANGE_PASSWORD_PAGE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>JMedia - Change password</title>
    <link rel="stylesheet" href="/css/bulma.min.css">
    <link rel="stylesheet" href="/css/jmedia-unified.css">
    <link rel="icon" type="image/x-icon" href="logo.png">
</head>
<body class="has-background-light">
    <div class="hero is-fullheight">
        <div class="hero-body">
            <div class="container">
                <div class="columns is-centered">
                    <div class="column is-one-third">
                        <div class="box">
                            <div class="has-text-centered mb-5">
                                <h1 class="title is-4">Choose a new password</h1>
                                <p class="subtitle is-6">
                                    This account is still using a generated password.
                                    Set your own to continue.
                                </p>
                            </div>

                            <form id="changeForm" onsubmit="submitChange(event)">
                                <div class="field">
                                    <label class="label" for="currentPassword">Current password</label>
                                    <div class="control">
                                        <input class="input" type="password" id="currentPassword"
                                               autocomplete="current-password" required>
                                    </div>
                                </div>

                                <div class="field">
                                    <label class="label" for="newPassword">New password</label>
                                    <div class="control">
                                        <input class="input" type="password" id="newPassword"
                                               autocomplete="new-password" minlength="12" required>
                                    </div>
                                    <p class="help">At least 12 characters.</p>
                                </div>

                                <div class="field">
                                    <label class="label" for="confirmPassword">Repeat new password</label>
                                    <div class="control">
                                        <input class="input" type="password" id="confirmPassword"
                                               autocomplete="new-password" minlength="12" required>
                                    </div>
                                </div>

                                <div class="field">
                                    <div class="control">
                                        <button class="button is-primary is-fullwidth" type="submit"
                                                id="submitButton">Save password</button>
                                    </div>
                                </div>

                                <div id="errorMessage" class="notification is-danger is-hidden"></div>
                                <div id="successMessage" class="notification is-success is-hidden"></div>
                            </form>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    </div>

    <script>
        function submitChange(event) {
            event.preventDefault();

            var current = document.getElementById('currentPassword').value;
            var next = document.getElementById('newPassword').value;
            var confirm = document.getElementById('confirmPassword').value;
            var button = document.getElementById('submitButton');
            var error = document.getElementById('errorMessage');
            var success = document.getElementById('successMessage');

            error.classList.add('is-hidden');
            success.classList.add('is-hidden');

            if (next !== confirm) {
                error.textContent = 'The two new passwords do not match.';
                error.classList.remove('is-hidden');
                return;
            }

            button.disabled = true;
            button.classList.add('is-loading');

            fetch('/api/auth/change-password', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify({ currentPassword: current, newPassword: next })
            })
            .then(function (response) {
                return response.json().then(function (body) {
                    return { ok: response.ok, body: body };
                });
            })
            .then(function (result) {
                if (!result.ok) {
                    error.textContent = (result.body && (result.body.error || result.body.message))
                        || 'Could not change the password.';
                    error.classList.remove('is-hidden');
                    return;
                }
                success.textContent = 'Password updated. Taking you to the app...';
                success.classList.remove('is-hidden');
                setTimeout(function () { window.location.href = '/'; }, 1200);
            })
            .catch(function (err) {
                console.error('[change-password] request failed', err);
                error.textContent = 'Network error while changing the password.';
                error.classList.remove('is-hidden');
            })
            .finally(function () {
                button.disabled = false;
                button.classList.remove('is-loading');
            });
        }
    </script>
</body>
</html>"##;

/// `GET /login.html` (generated page in Java `AuthController`).
pub async fn login_page(RawQuery(raw_query): RawQuery) -> Response {
    let redirect = sanitize_login_redirect(raw_query.as_deref());
    let html = LOGIN_PAGE_TEMPLATE.replace("__REDIRECT_URL__", &redirect);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response()
}

/// `GET /change-password.html` (generated page in Java `ChangePasswordController`).
pub async fn change_password_page() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        CHANGE_PASSWORD_PAGE,
    )
        .into_response()
}
