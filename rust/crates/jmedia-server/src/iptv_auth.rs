//! Username/password authentication for IPTV/Xtream endpoints
//! (`AuthService.authenticate`), sharing the same user table and bcrypt hashes
//! as the web login.

use jmedia_core::auth::verify_password;
use jmedia_db::repo::{self, UserRow};
use tracing::warn;

use crate::AppState;

pub async fn authenticate(state: &AppState, username: &str, password: &str) -> Option<UserRow> {
    let user = repo::find_user_by_username(&state.settings, username)
        .await
        .ok()
        .flatten()?;
    let hash = user.password_hash.clone()?;
    let pw = password.to_string();
    let ok = match tokio::task::spawn_blocking(move || verify_password(&pw, &hash)).await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "IPTV auth password verification task failed for '{}': {}",
                username, e
            );
            false
        }
    };
    if ok { Some(user) } else { None }
}
