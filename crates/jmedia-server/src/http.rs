//! Small HTTP helpers shared by handlers.

use axum::Json;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use jmedia_core::api::ApiResponse;
use serde::Serialize;

/// `200 OK` with the `{success, data, error}` envelope.
pub fn ok<T: Serialize>(data: T) -> Response {
    (StatusCode::OK, Json(ApiResponse::success(data))).into_response()
}

/// `200 OK` with `{"success":true}` (`ApiResponse.success(null)` in Java).
pub fn ok_empty() -> Response {
    (StatusCode::OK, Json(ApiResponse::<()>::empty())).into_response()
}

/// Error response with the `{success:false, error}` envelope.
pub fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(ApiResponse::<()>::error(message))).into_response()
}

/// Plain-text response (used by the profile endpoints, which return bare strings).
pub fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (status, body.into()).into_response()
}

/// JSON response without the envelope (e.g. profile JSON arrays, logout body).
pub fn raw_json<T: Serialize>(body: T) -> Response {
    (StatusCode::OK, Json(body)).into_response()
}

/// Decode a single `application/x-www-form-urlencoded` component (`+` → space,
/// `%XX` → byte).
pub fn decode_form_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Java `String.split("\\s+")` (limit 0) over ASCII regex whitespace.
/// Leading empty segments are retained; trailing empty segments are removed.
pub fn java_split_whitespace(value: &str) -> Vec<String> {
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r');
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_ws = false;
    for ch in value.chars() {
        if is_ws(ch) {
            if !in_ws {
                tokens.push(std::mem::take(&mut current));
                in_ws = true;
            }
        } else {
            current.push(ch);
            in_ws = false;
        }
    }
    if !in_ws {
        tokens.push(current);
    }
    while tokens.last().is_some_and(|t| t.is_empty()) {
        tokens.pop();
    }
    tokens
}

/// Parse an `application/x-www-form-urlencoded` body into a key/value map.
/// Later duplicate keys overwrite earlier ones (same as a servlet form map).
pub fn parse_form_body(body: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for part in body.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = match part.split_once('=') {
            Some((k, v)) => (decode_form_component(k), decode_form_component(v)),
            None => (decode_form_component(part), String::new()),
        };
        map.insert(key, value);
    }
    map
}

/// True when the request's Content-Type media type matches `expected`
/// (parameters such as `; charset=utf-8` are ignored; `expected` is lower-case).
pub fn content_type_is(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(expected)
        })
        .unwrap_or(false)
}

/// JAX-RS `@Consumes` enforcement: returns 415 when the request media type
/// does not match the expected one (parameters such as `charset` ignored).
pub fn require_content_type(headers: &HeaderMap, expected: &str) -> Result<(), Response> {
    if content_type_is(headers, expected) {
        Ok(())
    } else {
        Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response())
    }
}

/// JAX-RS numeric `@QueryParam` conversion: a present but unparsable value
/// answers 404 before the resource method runs.
pub fn query_long(
    params: &std::collections::HashMap<String, String>,
    key: &str,
) -> Result<Option<i64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i64>()
            .map(Some)
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

pub fn query_int(
    params: &std::collections::HashMap<String, String>,
    key: &str,
) -> Result<Option<i64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<i32>()
            .map(|value| Some(value as i64))
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

pub fn query_double(
    params: &std::collections::HashMap<String, String>,
    key: &str,
) -> Result<Option<f64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<f64>()
            .map(Some)
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

pub fn query_float(
    params: &std::collections::HashMap<String, String>,
    key: &str,
) -> Result<Option<f64>, Response> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => raw
            .parse::<f32>()
            .map(|value| Some(value as f64))
            .map_err(|_| StatusCode::NOT_FOUND.into_response()),
    }
}

/// Read the `JMEDIA_SESSION` cookie value from request headers.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split([';', ',']) {
        let cookie = part.trim();
        if let Some(value) = cookie.strip_prefix("JMEDIA_SESSION=") {
            let v = value.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// `Set-Cookie` header value for a new session (matches Java `NewCookie.Builder`).
pub fn session_set_cookie(session_id: &str, secure: bool) -> String {
    let mut c =
        format!("JMEDIA_SESSION={session_id}; Path=/; Max-Age=604800; HttpOnly; SameSite=Lax");
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// `Set-Cookie` header value that clears the session cookie.
pub fn session_clear_cookie() -> String {
    "JMEDIA_SESSION=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax".to_string()
}
