//! Pairing-claim repository (`Models.Settings.PairingClaim` in the settings database).
//!
//! Port of the Panache queries used by `Services.PairingService`.

use sqlx::{FromRow, SqlitePool};

#[derive(Debug, Clone, FromRow)]
pub struct PairingClaimRow {
    pub id: i64,
    pub code: Option<String>,
    pub status: Option<String>,
    pub created_at: Option<String>,
    pub expires_at: Option<String>,
    pub target_url: Option<String>,
    pub profile_id: Option<i64>,
    pub device_name: Option<String>,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub token: Option<String>,
    pub token_expires_at: Option<String>,
    pub poll_count: i64,
}

const PAIRING_COLS: &str = "id, code, status, created_at, expires_at, target_url, profile_id, \
     device_name, user_id, username, token, token_expires_at, poll_count";

pub async fn find_by_code(
    pool: &SqlitePool,
    code: &str,
) -> Result<Option<PairingClaimRow>, sqlx::Error> {
    sqlx::query_as::<_, PairingClaimRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {PAIRING_COLS} FROM pairing_claim WHERE code = ?1 LIMIT 1"
    )))
    .bind(code)
    .fetch_optional(pool)
    .await
}

/// `PairingClaim.findLiveToken`: token matching a CLAIMED claim only.
pub async fn find_live_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<PairingClaimRow>, sqlx::Error> {
    if token.trim().is_empty() {
        return Ok(None);
    }
    sqlx::query_as::<_, PairingClaimRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {PAIRING_COLS} FROM pairing_claim WHERE token = ?1 AND status = 'CLAIMED' LIMIT 1"
    )))
    .bind(token)
    .fetch_optional(pool)
    .await
}

pub async fn insert_pairing_claim(
    pool: &SqlitePool,
    code: &str,
    status: &str,
    created_at: &str,
    expires_at: &str,
) -> Result<i64, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO pairing_claim (code, status, created_at, expires_at, poll_count) \
         VALUES (?1, ?2, ?3, ?4, 0)",
    )
    .bind(code)
    .bind(status)
    .bind(created_at)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(res.last_insert_rowid())
}

/// Persists the status and poll counter updated by `PairingService.land`.
pub async fn update_claim_land(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    poll_count: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pairing_claim SET status = ?1, poll_count = ?2 WHERE id = ?3")
        .bind(status)
        .bind(poll_count)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_claim_status(
    pool: &SqlitePool,
    id: i64,
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pairing_claim SET status = ?1 WHERE id = ?2")
        .bind(status)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn update_claim_claimed(
    pool: &SqlitePool,
    id: i64,
    target_url: &str,
    profile_id: i64,
    device_name: &str,
    user_id: &str,
    username: &str,
    token: &str,
    token_expires_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE pairing_claim SET status = 'CLAIMED', target_url = ?1, profile_id = ?2, \
         device_name = ?3, user_id = ?4, username = ?5, token = ?6, token_expires_at = ?7 \
         WHERE id = ?8",
    )
    .bind(target_url)
    .bind(profile_id)
    .bind(device_name)
    .bind(user_id)
    .bind(username)
    .bind(token)
    .bind(token_expires_at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Marks an expired token's claim EXPIRED and clears the token.
pub async fn update_claim_expired_clear_token(
    pool: &SqlitePool,
    id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pairing_claim SET status = 'EXPIRED', token = NULL WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Marks a redeemed claim REDEEMED and clears the single-use token.
pub async fn update_claim_redeemed_clear_token(
    pool: &SqlitePool,
    id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE pairing_claim SET status = 'REDEEMED', token = NULL WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `PairingService.sweepExpired`: delete lapsed PENDING/CLAIMED claims, then
/// CLAIMED claims whose token has expired. Returns total rows deleted.
pub async fn sweep_expired_claims(pool: &SqlitePool, now: &str) -> Result<u64, sqlx::Error> {
    let claims = sqlx::query(
        "DELETE FROM pairing_claim WHERE (status = 'PENDING' OR status = 'CLAIMED') \
         AND expires_at < ?1",
    )
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    let dead =
        sqlx::query("DELETE FROM pairing_claim WHERE status = 'CLAIMED' AND token_expires_at < ?1")
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected();
    Ok(claims + dead)
}
