//! Auth helpers ported from the Java backend.
//!
//! - `BootstrapCredentials.java` (bootstrap password generation, policy, legacy defaults)
//! - `Utils/IpResolutionUtils.java` (CIDR matching)
//! - `Services/SessionService.java` (session id generation)
//! - `Models/Settings/User.java` (bcrypt hashing/verification)

use std::net::IpAddr;
use std::str::FromStr;

/// Minimum length for any password set through the change-password flow.
pub const MIN_PASSWORD_LENGTH: usize = 12;

/// Passwords that older builds hardcoded and created on every fresh install.
pub const LEGACY_DEFAULTS: [&str; 2] = ["changeme1234", "custom password1234"];

/// Default local-network CIDRs (non-`Secure` session cookie), matching
/// `jmedia.local-network-cidrs` in `application.properties`.
pub const DEFAULT_LOCAL_NETWORK_CIDRS: &str =
    "192.168.100.0/24,192.168.1.0/24,10.50.0.0/24,127.0.0.1/32,::1/128";

/// Generate a one-time bootstrap password.
///
/// Java uses 18 random bytes base64url-encoded (24 chars). Rust uses 24 hex chars
/// from two UUIDv4 values (same URL-safe alphabet, 96 bits from a CSPRNG).
pub fn generate_bootstrap_password() -> String {
    let a = uuid::Uuid::new_v4().simple().to_string();
    let b = uuid::Uuid::new_v4().simple().to_string();
    format!("{}{}", &a[..12], &b[..12])
}

/// True when the password is one that older builds shipped as a default.
pub fn is_legacy_default(password: &str) -> bool {
    LEGACY_DEFAULTS.contains(&password)
}

/// True when `password` is acceptable for a user-chosen password.
pub fn meets_policy(password: Option<&str>) -> bool {
    match password {
        Some(p) => p.chars().count() >= MIN_PASSWORD_LENGTH && !is_legacy_default(p),
        None => false,
    }
}

/// Human-readable policy, used verbatim in API error responses.
pub fn policy_message() -> String {
    format!(
        "Password must be at least {MIN_PASSWORD_LENGTH} characters and must not be a previously shipped default."
    )
}

/// Hash a password with bcrypt (blocking; call from `spawn_blocking`).
pub fn hash_password(password: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
}

/// Verify a password against a stored bcrypt hash (`$2a$`, `$2b$`, `$2y$`).
/// Blocking; call from `spawn_blocking`.
pub fn verify_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return false;
    }
    bcrypt::verify(password, hash).unwrap_or(false)
}

/// New session id (UUID v4 string, same format as Java `UUID.randomUUID()`).
pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Parse a comma-separated CIDR list (used for `jmedia.local-network-cidrs`).
pub fn parse_cidr_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// True when `ip_str` is contained in any of the provided CIDR ranges or exact-IP entries.
/// Mirrors `IpResolutionUtils.isInAnyCidr`.
pub fn is_in_any_cidr(ip_str: &str, cidrs: &[String]) -> bool {
    let Ok(ip) = IpAddr::from_str(ip_str.trim()) else {
        return false;
    };
    cidrs.iter().any(|entry| ip_in_cidr(ip, entry.trim()))
}

/// True when `ip` is inside `cidr` (`a.b.c.d/nn` or exact host). Address families must match.
pub fn ip_in_cidr(ip: IpAddr, cidr: &str) -> bool {
    if cidr.is_empty() {
        return false;
    }
    match cidr.split_once('/') {
        None => IpAddr::from_str(cidr).map(|net| net == ip).unwrap_or(false),
        Some((net_str, prefix_str)) => {
            let Ok(net) = IpAddr::from_str(net_str.trim()) else {
                return false;
            };
            let Ok(prefix) = prefix_str.trim().parse::<u32>() else {
                return false;
            };
            match (ip, net) {
                (IpAddr::V4(a), IpAddr::V4(b)) => {
                    if prefix > 32 {
                        return false;
                    }
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u32::MAX << (32 - prefix)
                    };
                    (u32::from(a) & mask) == (u32::from(b) & mask)
                }
                (IpAddr::V6(a), IpAddr::V6(b)) => {
                    if prefix > 128 {
                        return false;
                    }
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u128::MAX << (128 - prefix)
                    };
                    (u128::from(a) & mask) == (u128::from(b) & mask)
                }
                _ => false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_rules_match_java() {
        assert!(!meets_policy(None));
        assert!(!meets_policy(Some("short")));
        assert!(!meets_policy(Some("changeme1234")));
        assert!(!meets_policy(Some("custom password1234")));
        assert!(meets_policy(Some("a-very-long-password")));
        assert!(policy_message().contains("12"));
    }

    #[test]
    fn cidr_matching() {
        let cidrs = parse_cidr_list(DEFAULT_LOCAL_NETWORK_CIDRS);
        assert!(is_in_any_cidr("127.0.0.1", &cidrs));
        assert!(is_in_any_cidr("::1", &cidrs));
        assert!(is_in_any_cidr("10.50.0.7", &cidrs));
        // 10.50.0.0/24 only covers the last octet, so .1.x is outside it (Java default list).
        assert!(!is_in_any_cidr("10.50.1.112", &cidrs));
        assert!(!is_in_any_cidr("8.8.8.8", &cidrs));
        assert!(!is_in_any_cidr("not-an-ip", &cidrs));
    }

    #[test]
    fn password_hash_roundtrip() {
        let hash = hash_password("correct horse battery").expect("hash");
        assert!(verify_password("correct horse battery", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("x", ""));
    }
}
