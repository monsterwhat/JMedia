use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use jmedia_core::auth::{DEFAULT_LOCAL_NETWORK_CIDRS, parse_cidr_list};

/// Server configuration (environment-driven for now; mirrors `application.properties`).
#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub home_dir: PathBuf,
    pub log_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub max_log_files: usize,
    /// CIDRs that receive a non-`Secure` session cookie (`jmedia.local-network-cidrs`).
    pub local_network_cidrs: Vec<String>,
    /// Session inactivity timeout in seconds (Java: 30 days).
    pub session_timeout_secs: i64,
    /// Default music library path (`$HOME/Music`, as `SettingsService.initializeDefaultFields`).
    pub default_music_path: String,
    /// Default video library path (`$HOME/Videos`).
    pub default_video_path: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let host = std::env::var("JMEDIA_HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        let port: u16 = std::env::var("JMEDIA_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8080);
        let bind: SocketAddr = format!("{host}:{port}")
            .parse()
            .with_context(|| format!("invalid bind address {host}:{port}"))?;

        let user_home_dir = user_home();
        let default_music_path = user_home_dir.join("Music").to_string_lossy().to_string();
        let default_video_path = user_home_dir.join("Videos").to_string_lossy().to_string();
        let home_dir = std::env::var_os("JMEDIA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home_dir.join(".jmedia"));
        let log_dir = home_dir.join("logs");
        let assets_dir = std::env::var_os("JMEDIA_ASSETS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"));
        let max_log_files = std::env::var("JMEDIA_LOG_MAX_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let cidrs_raw = std::env::var("JMEDIA_LOCAL_NETWORK_CIDRS")
            .unwrap_or_else(|_| DEFAULT_LOCAL_NETWORK_CIDRS.to_string());
        let local_network_cidrs = parse_cidr_list(&cidrs_raw);

        Ok(Self {
            bind,
            home_dir,
            log_dir,
            assets_dir,
            max_log_files,
            local_network_cidrs,
            session_timeout_secs: 30 * 24 * 60 * 60,
            default_music_path,
            default_video_path,
        })
    }
}

fn user_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}
