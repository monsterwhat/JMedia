//! Settings-database repositories (users, sessions, profiles, settings).
//!
//! Port target: Panache queries in `UserService`, `SessionService`, `ProfileService`,
//! `SettingsService` and the static finders on the entity classes.

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

// ---------------------------------------------------------------- users

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    #[serde(skip_serializing)]
    pub password_hash: Option<String>,
    pub group_name: Option<String>,
    pub last_login_at: Option<String>,
    pub announced_at: Option<String>,
    pub must_change_password: Option<i64>,
}

impl UserRow {
    pub fn is_admin(&self) -> bool {
        self.group_name.as_deref() == Some("admin")
    }

    pub fn password_change_required(&self) -> bool {
        self.must_change_password == Some(1)
    }
}

pub async fn find_user_by_username(
    pool: &SqlitePool,
    username: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    sqlx::query_as::<_, UserRow>(
        "SELECT id, username, password_hash, group_name, last_login_at, announced_at, must_change_password \
         FROM app_user WHERE username = ?1",
    )
    .bind(username)
    .fetch_optional(pool)
    .await
}

pub async fn find_user_by_id(pool: &SqlitePool, id: i64) -> Result<Option<UserRow>, sqlx::Error> {
    sqlx::query_as::<_, UserRow>(
        "SELECT id, username, password_hash, group_name, last_login_at, announced_at, must_change_password \
         FROM app_user WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn list_users(pool: &SqlitePool) -> Result<Vec<UserRow>, sqlx::Error> {
    sqlx::query_as::<_, UserRow>(
        "SELECT id, username, password_hash, group_name, last_login_at, announced_at, must_change_password \
         FROM app_user ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

pub async fn create_user(
    pool: &SqlitePool,
    username: &str,
    password_hash: &str,
    group_name: &str,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO app_user (username, password_hash, group_name, must_change_password) VALUES (?1, ?2, ?3, 0)",
    )
    .bind(username)
    .bind(password_hash)
    .bind(group_name)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn update_user(
    pool: &SqlitePool,
    id: i64,
    username: Option<&str>,
    password_hash: Option<&str>,
    group_name: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE app_user SET username = COALESCE(?2, username), \
         password_hash = COALESCE(?3, password_hash), group_name = COALESCE(?4, group_name) WHERE id = ?1",
    )
    .bind(id)
    .bind(username)
    .bind(password_hash)
    .bind(group_name)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_user(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM app_user WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn set_last_login(pool: &SqlitePool, id: i64, now: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE app_user SET last_login_at = ?2 WHERE id = ?1")
        .bind(id)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// Replace a user's password with one they chose and clear the bootstrap flag.
pub async fn change_password(
    pool: &SqlitePool,
    username: &str,
    password_hash: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE app_user SET password_hash = ?2, must_change_password = 0 WHERE username = ?1",
    )
    .bind(username)
    .bind(password_hash)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn user_requires_password_change(
    pool: &SqlitePool,
    username: &str,
) -> Result<bool, sqlx::Error> {
    let flag: Option<Option<i64>> =
        sqlx::query_scalar("SELECT must_change_password FROM app_user WHERE username = ?1")
            .bind(username)
            .fetch_optional(pool)
            .await?;
    Ok(matches!(flag, Some(Some(1))))
}

// ---------------------------------------------------------------- sessions

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRow {
    pub id: i64,
    pub session_id: String,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub created_at: Option<String>,
    pub last_activity: Option<String>,
    pub active: bool,
}

pub async fn create_session(
    pool: &SqlitePool,
    session_id: &str,
    user_id: &str,
    username: &str,
    ip_address: &str,
    user_agent: Option<&str>,
    now: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO session (session_id, user_id, username, ip_address, user_agent, created_at, last_activity, active) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 1)",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(username)
    .bind(ip_address)
    .bind(user_agent)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn find_session(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<SessionRow>, sqlx::Error> {
    sqlx::query_as::<_, SessionRow>(
        "SELECT id, session_id, user_id, username, ip_address, user_agent, created_at, last_activity, active FROM session WHERE session_id = ?1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

pub async fn touch_session(
    pool: &SqlitePool,
    session_id: &str,
    now: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE session SET last_activity = ?2, active = 1 WHERE session_id = ?1")
        .bind(session_id)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn delete_session(pool: &SqlitePool, session_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM session WHERE session_id = ?1")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn revoke_session(pool: &SqlitePool, session_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE session SET active = 0 WHERE session_id = ?1")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn list_active_sessions(pool: &SqlitePool) -> Result<Vec<SessionRow>, sqlx::Error> {
    sqlx::query_as::<_, SessionRow>(
        "SELECT id, session_id, user_id, username, ip_address, user_agent, created_at, last_activity, active FROM session WHERE active = 1 ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

pub async fn list_sessions_by_user(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<SessionRow>, sqlx::Error> {
    sqlx::query_as::<_, SessionRow>(
        "SELECT id, session_id, user_id, username, ip_address, user_agent, created_at, last_activity, active FROM session WHERE user_id = ?1 AND active = 1 ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// Delete sessions whose `last_activity` is older than `cutoff` (ISO-8601 text compares lexicographically).
pub async fn cleanup_expired_sessions(pool: &SqlitePool, cutoff: &str) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM session WHERE last_activity < ?1 AND active = 1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

pub async fn delete_sessions_by_user(pool: &SqlitePool, user_id: &str) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM session WHERE user_id = ?1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

// ---------------------------------------------------------------- profiles

#[derive(Debug, Clone, FromRow)]
pub struct ProfileRow {
    pub id: i64,
    pub name: String,
    pub is_main_profile: bool,
    pub sidebar_position: String,
    pub hls_streaming: bool,
    pub user_id: Option<i64>,
    pub hidden_playlist_ids_json: Option<String>,
}

impl ProfileRow {
    pub fn hidden_ids(&self) -> Vec<i64> {
        self.hidden_playlist_ids_json
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| serde_json::from_str::<Vec<i64>>(s).ok())
            .unwrap_or_default()
    }

    pub fn to_json(&self) -> ProfileJson {
        ProfileJson {
            id: self.id,
            name: self.name.clone(),
            is_main_profile: self.is_main_profile,
            sidebar_position: self.sidebar_position.clone(),
            hls_streaming: self.hls_streaming,
            user_id: self.user_id,
            hidden_playlist_ids_json: self.hidden_playlist_ids_json.clone(),
            // Lombok exposes the public `isMainProfile` field under its raw name
            // and also generates a JavaBean getter, which Jackson serializes as
            // `mainProfile`. Both keys appear in the Java wire payload.
            main_profile: self.is_main_profile,
            hidden_playlist_ids: self.hidden_ids(),
        }
    }
}

/// JSON shape of the Java `Profile` entity (fields + `hiddenPlaylistIds` getter).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileJson {
    pub id: i64,
    pub name: String,
    pub is_main_profile: bool,
    pub sidebar_position: String,
    pub hls_streaming: bool,
    pub user_id: Option<i64>,
    pub hidden_playlist_ids_json: Option<String>,
    pub main_profile: bool,
    pub hidden_playlist_ids: Vec<i64>,
}

pub async fn find_profile_by_id(
    pool: &SqlitePool,
    id: i64,
) -> Result<Option<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT id, name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json FROM profile WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Every profile across all users (used for hidden-playlist cleanup).
pub async fn list_all_profiles(pool: &SqlitePool) -> Result<Vec<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT id, name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json FROM profile ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

pub async fn list_profiles_by_user(
    pool: &SqlitePool,
    user_id: i64,
) -> Result<Vec<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT id, name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json FROM profile WHERE user_id = ?1 ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

pub async fn find_main_profile_by_user(
    pool: &SqlitePool,
    user_id: i64,
) -> Result<Option<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT id, name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json FROM profile WHERE user_id = ?1 AND is_main_profile = 1 LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

pub async fn find_profile_by_name_and_user(
    pool: &SqlitePool,
    name: &str,
    user_id: i64,
) -> Result<Option<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(
        "SELECT id, name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json FROM profile WHERE name = ?1 AND user_id = ?2 LIMIT 1",
    )
    .bind(name)
    .bind(user_id)
    .fetch_optional(pool)
    .await
}

pub async fn create_profile(
    pool: &SqlitePool,
    name: &str,
    user_id: i64,
    is_main: bool,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO profile (name, is_main_profile, sidebar_position, hls_streaming, user_id, hidden_playlist_ids_json) \
         VALUES (?1, ?2, 'left', 0, ?3, '[]')",
    )
    .bind(name)
    .bind(if is_main { 1 } else { 0 })
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

pub async fn rename_profile(pool: &SqlitePool, id: i64, name: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("UPDATE profile SET name = ?2 WHERE id = ?1")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_profile(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM profile WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_profiles_by_user(pool: &SqlitePool, user_id: i64) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM profile WHERE user_id = ?1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Add (`hidden = true`) or remove a playlist id from the profile's hidden list.
pub async fn set_playlist_hidden(
    pool: &SqlitePool,
    profile_id: i64,
    playlist_id: i64,
    hidden: bool,
) -> Result<bool, sqlx::Error> {
    let Some(profile) = find_profile_by_id(pool, profile_id).await? else {
        return Ok(false);
    };
    let mut ids = profile.hidden_ids();
    if hidden {
        if !ids.contains(&playlist_id) {
            ids.push(playlist_id);
        }
    } else {
        ids.retain(|id| *id != playlist_id);
    }
    let json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
    sqlx::query("UPDATE profile SET hidden_playlist_ids_json = ?2 WHERE id = ?1")
        .bind(profile_id)
        .bind(json)
        .execute(pool)
        .await?;
    Ok(true)
}
