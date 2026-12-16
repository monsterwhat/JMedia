//! Xtream playback session lifecycle (port of `Services/XtreamSessionService.java`).
//! All timestamps are stored as RFC3339 UTC strings.

use chrono::{DateTime, Utc};
use jmedia_db::xtream_session_repo::{self, XtreamSessionRow};
use sqlx::SqlitePool;
use tracing::{debug, info, warn};
use uuid::Uuid;

const STALE_LIVE_SECONDS: i64 = 180;
const SAFETY_STALE_SECONDS: i64 = 600;
const PRUNE_AGE_DAYS: i64 = 30;
const HEARTBEAT_MIN_INTERVAL_SECONDS: i64 = 15;

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_instant(value: Option<&str>) -> Option<DateTime<Utc>> {
    let raw = value?;
    match DateTime::parse_from_rfc3339(raw) {
        Ok(dt) => Some(dt.with_timezone(&Utc)),
        Err(e) => {
            debug!("Xtream session: could not parse instant '{}': {}", raw, e);
            None
        }
    }
}

/// `startSession`: always creates a new session row.
#[allow(clippy::too_many_arguments)]
pub async fn start_session(
    pool: &SqlitePool,
    session_type: &str,
    username: &str,
    user_id: &str,
    stream_id: Option<i64>,
    ext: Option<&str>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    title: Option<&str>,
) -> Result<XtreamSessionRow, sqlx::Error> {
    let now = now_iso();
    let mut row = XtreamSessionRow {
        id: 0,
        session_id: Some(Uuid::new_v4().to_string()),
        user_id: Some(user_id.to_string()),
        username: Some(username.to_string()),
        session_type: Some(session_type.to_string()),
        stream_id,
        ext: ext.map(str::to_string),
        ip_address: ip_address.map(str::to_string),
        user_agent: user_agent.map(str::to_string),
        title: title.map(str::to_string),
        started_at: Some(now.clone()),
        ended_at: None,
        duration_seconds: 0,
        end_reason: None,
        active: true,
        last_activity: Some(now),
        reached_end: None,
    };
    let id = xtream_session_repo::insert_xtream_session(pool, &row).await?;
    row.id = id;
    info!(
        "Xtream session started: sessionId={} type={} streamId={} user={} ip={} title={}",
        row.session_id.as_deref().unwrap_or(""),
        session_type,
        stream_id
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        username,
        ip_address.unwrap_or("null"),
        title.unwrap_or("null")
    );
    Ok(row)
}

/// `startOrReuse`: reuse the active row for the same user/type/stream while
/// within its liveness window; otherwise start a new one.
#[allow(clippy::too_many_arguments)]
pub async fn start_or_reuse(
    pool: &SqlitePool,
    session_type: &str,
    username: &str,
    user_id: &str,
    stream_id: Option<i64>,
    ext: Option<&str>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    title: Option<&str>,
) -> Result<XtreamSessionRow, sqlx::Error> {
    let now = Utc::now();
    let window = if session_type == "live" {
        STALE_LIVE_SECONDS
    } else {
        SAFETY_STALE_SECONDS
    };
    let existing =
        xtream_session_repo::find_active_xtream_session(pool, username, session_type, stream_id)
            .await?;
    if let Some(mut session) = existing {
        let last = parse_instant(session.last_activity.as_deref());
        let alive = last.is_some_and(|t| t + chrono::Duration::seconds(window) > now);
        if alive {
            let mut changed = false;
            let since = last.map(|t| (now - t).num_seconds()).unwrap_or(i64::MAX);
            if since >= HEARTBEAT_MIN_INTERVAL_SECONDS {
                session.last_activity =
                    Some(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                changed = true;
            }
            if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty())
                && session.user_agent.as_deref() != Some(ua)
            {
                session.user_agent = Some(ua.to_string());
                changed = true;
            }
            if let Some(t) = title.filter(|s| !s.trim().is_empty())
                && session.title.as_deref() != Some(t)
            {
                session.title = Some(t.to_string());
                changed = true;
            }
            if changed
                && let Err(e) = xtream_session_repo::save_xtream_session(pool, &session).await
            {
                warn!(
                    "Xtream session: could not refresh reused session {}: {}",
                    session.id, e
                );
            }
            debug!(
                "Reusing Xtream session {} for {} {} (stream {:?})",
                session.session_id.as_deref().unwrap_or(""),
                username,
                session_type,
                stream_id
            );
            return Ok(session);
        }
    }
    start_session(
        pool,
        session_type,
        username,
        user_id,
        stream_id,
        ext,
        ip_address,
        user_agent,
        title,
    )
    .await
}

fn touch(session: &mut XtreamSessionRow, at: DateTime<Utc>) {
    if !session.active {
        return;
    }
    let now = at;
    if let Some(last) = parse_instant(session.last_activity.as_deref())
        && (now - last).num_seconds() < HEARTBEAT_MIN_INTERVAL_SECONDS
    {
        return;
    }
    session.last_activity = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
}

pub async fn bump_activity(pool: &SqlitePool, session_id: i64, at: Option<DateTime<Utc>>) {
    if let Ok(Some(mut row)) =
        xtream_session_repo::find_xtream_session_by_id(pool, session_id).await
    {
        touch(&mut row, at.unwrap_or_else(Utc::now));
        if let Err(e) = xtream_session_repo::save_xtream_session(pool, &row).await {
            warn!(
                "Xtream session: could not bump activity for {}: {}",
                session_id, e
            );
        }
    }
}

pub async fn bump_by_session_id(pool: &SqlitePool, session_id: &str, at: Option<DateTime<Utc>>) {
    if session_id.trim().is_empty() {
        return;
    }
    if let Ok(Some(mut row)) =
        xtream_session_repo::find_xtream_session_by_session_id(pool, session_id).await
    {
        touch(&mut row, at.unwrap_or_else(Utc::now));
        if let Err(e) = xtream_session_repo::save_xtream_session(pool, &row).await {
            warn!(
                "Xtream session: could not bump activity for '{}': {}",
                session_id, e
            );
        }
    }
}

/// `endSession`: close a session row (idempotent for already-ended rows).
pub async fn end_session(
    pool: &SqlitePool,
    session: &XtreamSessionRow,
    reason: &str,
    reached_end: bool,
) {
    if session.id == 0 {
        return;
    }
    let Ok(Some(mut managed)) =
        xtream_session_repo::find_xtream_session_by_id(pool, session.id).await
    else {
        debug!(
            "Xtream session id={} not found, ignoring end with reason {}",
            session.id, reason
        );
        return;
    };
    if managed.ended_at.is_some() {
        debug!(
            "Xtream session {} already ended, ignoring end with reason {}",
            managed.session_id.as_deref().unwrap_or(""),
            reason
        );
        return;
    }
    let now = Utc::now();
    let duration = parse_instant(managed.started_at.as_deref())
        .map(|start| (now - start).num_seconds().max(0))
        .unwrap_or(0);
    managed.ended_at = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    managed.duration_seconds = duration;
    managed.end_reason = Some(reason.to_string());
    managed.active = false;
    managed.last_activity = managed.ended_at.clone();
    if reached_end {
        managed.reached_end = Some(true);
    }
    if let Err(e) = xtream_session_repo::save_xtream_session(pool, &managed).await {
        warn!(
            "Xtream session: could not end session {}: {}",
            managed.id, e
        );
    }
    info!(
        "Xtream session ended: sessionId={} duration={}s reason={} reachedEnd={}",
        managed.session_id.as_deref().unwrap_or(""),
        duration,
        reason,
        reached_end
    );
}

pub async fn end_by_device_token(pool: &SqlitePool, device_token: Option<&str>, reason: &str) {
    let Some(token) = device_token else {
        return;
    };
    let Some(session_id) = token.strip_prefix("xtream:") else {
        return;
    };
    let Ok(Some(session)) =
        xtream_session_repo::find_xtream_session_by_session_id(pool, session_id).await
    else {
        debug!("No Xtream session record for deviceToken {}", token);
        return;
    };
    end_session(pool, &session, reason, false).await;
}

/// Startup reconciliation: close sessions left active by a restart.
pub async fn close_active_on_startup(pool: &SqlitePool) -> usize {
    let active = match xtream_session_repo::list_active_xtream_sessions(pool).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(
                "Xtream session: could not list active sessions at startup: {}",
                e
            );
            return 0;
        }
    };
    for session in &active {
        end_session(pool, session, "server-restart", false).await;
    }
    if !active.is_empty() {
        info!(
            "Closed {} Xtream sessions left active by a server restart",
            active.len()
        );
    }
    active.len()
}

/// Refresh the heartbeat of the caller's most recent active live session.
pub async fn bump_live_activity(pool: &SqlitePool, username: &str) -> bool {
    if username.trim().is_empty() {
        return false;
    }
    let Ok(Some(mut session)) =
        xtream_session_repo::find_latest_active_live_session(pool, username).await
    else {
        return false;
    };
    session.last_activity = Some(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    if let Err(e) = xtream_session_repo::save_xtream_session(pool, &session).await {
        warn!(
            "Xtream session: could not bump live activity for '{}': {}",
            username, e
        );
        return false;
    }
    true
}

pub async fn find_by_session_id(pool: &SqlitePool, session_id: &str) -> Option<XtreamSessionRow> {
    if session_id.trim().is_empty() {
        return None;
    }
    match xtream_session_repo::find_xtream_session_by_session_id(pool, session_id).await {
        Ok(row) => row,
        Err(e) => {
            warn!("Xtream session lookup failed for '{}': {}", session_id, e);
            None
        }
    }
}

pub async fn list_recent(pool: &SqlitePool, limit: i64) -> Vec<XtreamSessionRow> {
    match xtream_session_repo::list_recent_xtream_sessions(pool, limit).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!("Xtream session: could not list recent sessions: {}", e);
            Vec::new()
        }
    }
}

pub async fn clear_history(pool: &SqlitePool) -> u64 {
    match xtream_session_repo::clear_xtream_sessions(pool).await {
        Ok(n) => {
            info!("Cleared Xtream session history: {} records", n);
            n
        }
        Err(e) => {
            warn!("Xtream session: could not clear history: {}", e);
            0
        }
    }
}

/// Close active sessions whose heartbeat is stale.
pub async fn close_stale_sessions(pool: &SqlitePool) {
    let active = match xtream_session_repo::list_active_xtream_sessions(pool).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!("Xtream session: could not list active sessions: {}", e);
            return;
        }
    };
    let now = Utc::now();
    let mut closed = 0usize;
    for session in &active {
        let Some(last) = parse_instant(session.last_activity.as_deref()) else {
            continue;
        };
        let is_live = session.session_type.as_deref() == Some("live");
        let limit = if is_live {
            STALE_LIVE_SECONDS
        } else {
            SAFETY_STALE_SECONDS
        };
        if last + chrono::Duration::seconds(limit) < now {
            let reason = if is_live { "disconnected" } else { "timeout" };
            end_session(pool, session, reason, false).await;
            closed += 1;
        }
    }
    if closed > 0 {
        info!("Closed {} stale Xtream sessions", closed);
    }
}

pub async fn prune_expired_sessions(pool: &SqlitePool) {
    let cutoff = (Utc::now() - chrono::Duration::days(PRUNE_AGE_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match xtream_session_repo::prune_xtream_sessions(pool, &cutoff).await {
        Ok((ended, zombies)) if ended > 0 || zombies > 0 => {
            info!(
                "Pruned Xtream sessions: {} ended, {} zombie active",
                ended, zombies
            );
        }
        Ok(_) => {}
        Err(e) => warn!("Xtream session: prune failed: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_instants() {
        let ts = parse_instant(Some("2026-12-15T10:00:00.000Z")).unwrap();
        assert!(ts.timestamp() > 1_700_000_000);
        assert!(parse_instant(Some("not-a-date")).is_none());
        assert!(parse_instant(None).is_none());
    }
}
