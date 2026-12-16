//! Request DTOs mirroring the inner classes used by the Java REST resources.

use serde::{Deserialize, Serialize};

/// `EnhancedAuthAPI.LoginRequest`
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: Option<String>,
    pub password: Option<String>,
    #[serde(default)]
    pub redirect_url: Option<String>,
}

/// `EnhancedAuthAPI.ChangePasswordRequest`
#[derive(Debug, Deserialize)]
pub struct ChangePasswordRequest {
    #[serde(rename = "currentPassword")]
    pub current_password: Option<String>,
    #[serde(rename = "newPassword")]
    pub new_password: Option<String>,
}

/// `UserManagementAPI.UserRequest`
#[derive(Debug, Deserialize)]
pub struct UserRequest {
    pub username: Option<String>,
    pub password: Option<String>,
    #[serde(rename = "groupName")]
    pub group_name: Option<String>,
}

/// `ProfileAPI.ProfileRequest`
#[derive(Debug, Deserialize)]
pub struct ProfileRequest {
    pub name: Option<String>,
}

/// Profile payload accepted by `PUT /api/profiles/{id}` (subset needed for rename).
#[derive(Debug, Deserialize)]
pub struct ProfileUpdateRequest {
    pub name: Option<String>,
}

/// Public user shape returned by admin endpoints.
#[derive(Debug, Serialize)]
pub struct UserSummary {
    pub id: i64,
    pub username: Option<String>,
    #[serde(rename = "groupName")]
    pub group_name: String,
}

/// `Session.toInfoMap()` shape used by `/api/users/sessions*`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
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

/// Profile JSON matching the Java `Profile` entity serialization.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDto {
    pub id: i64,
    pub name: String,
    pub is_main_profile: bool,
    pub sidebar_position: String,
    pub hls_streaming: bool,
    pub user_id: Option<i64>,
    pub hidden_playlist_ids_json: Option<String>,
    pub hidden_playlist_ids: Vec<i64>,
}
