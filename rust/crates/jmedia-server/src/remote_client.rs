//! HTTP client for talking to a peer JMedia instance
//! (port of `Services/RemoteJMediaClient.java`).

use std::time::Duration;

use serde_json::Value;
use tracing::{error, info};

use crate::sync_exchange::{SyncExchangeRequest, SyncExchangeResponse};

pub const CONNECT_TIMEOUT_SECONDS: u64 = 10;
pub const READ_TIMEOUT_SECONDS: u64 = 300;

pub struct RemoteJMediaClient {
    client: reqwest::Client,
}

impl Default for RemoteJMediaClient {
    fn default() -> Self {
        Self::new()
    }
}

pub fn truncate_body(body: &str) -> String {
    if body.chars().count() > 200 {
        let mut out: String = body.chars().take(200).collect();
        out.push_str("...");
        out
    } else {
        body.to_string()
    }
}

pub fn truncate_url(url: &str) -> String {
    let query_idx = url.find('?');
    let clean = match query_idx {
        Some(idx) if idx > 0 => &url[..idx],
        _ => url,
    };
    if clean.chars().count() > 100 {
        let mut out: String = clean.chars().take(100).collect();
        out.push_str("...");
        out
    } else {
        clean.to_string()
    }
}

fn json_node_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn classify_exchange_error(e: &reqwest::Error, url: &str) -> String {
    let lower = e.to_string().to_lowercase();
    if e.is_timeout() && e.is_connect() {
        return format!(
            "Connection timed out - server did not respond within {}s",
            CONNECT_TIMEOUT_SECONDS
        );
    }
    if e.is_connect() {
        if lower.contains("dns")
            || lower.contains("lookup")
            || lower.contains("name or service")
            || lower.contains("resolve")
        {
            return "Unknown host - check the server URL".to_string();
        }
        return "Connection refused - server is down or unreachable".to_string();
    }
    if lower.contains("tls") || lower.contains("ssl") || lower.contains("certificate") {
        return "SSL/TLS error - check HTTPS configuration".to_string();
    }
    format!("Sync request to {url} failed: {e}")
}

impl RemoteJMediaClient {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECONDS))
            .build()
            .unwrap_or_else(|e| {
                error!("RemoteJMediaClient: could not build HTTP client: {}", e);
                reqwest::Client::new()
            });
        Self { client }
    }

    pub async fn exchange(
        &self,
        base_url: &str,
        api_key: &str,
        request: &SyncExchangeRequest,
    ) -> Result<SyncExchangeResponse, String> {
        let url = format!("{}/api/sync/exchange", base_url.trim_end_matches('/'));
        let json_request = serde_json::to_string(request)
            .map_err(|e| format!("Could not serialize sync request: {e}"))?;
        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-JMedia-Sync-Key", api_key)
            .timeout(Duration::from_secs(READ_TIMEOUT_SECONDS))
            .body(json_request)
            .send()
            .await
            .map_err(|e| classify_exchange_error(&e, &url))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| format!("Could not read sync response from {url}: {e}"))?;
        if status.as_u16() == 401 {
            return Err("Authentication failed - invalid API key for remote server".to_string());
        }
        if status.as_u16() == 404 {
            return Err(
                "Sync endpoint not found on remote server (404) - check server version".to_string(),
            );
        }
        if !status.is_success() {
            let mut detail = String::new();
            if !body.trim().is_empty() {
                match serde_json::from_str::<Value>(&body) {
                    Ok(Value::Object(obj)) => {
                        if let Some(v) = json_node_text(obj.get("details")) {
                            detail = format!(" details={v}");
                        } else if let Some(v) = json_node_text(obj.get("error")) {
                            detail = format!(" error={v}");
                        } else if let Some(v) = json_node_text(obj.get("message")) {
                            detail = format!(" message={v}");
                        }
                    }
                    Ok(_) | Err(_) => {
                        detail = format!(" body={}", truncate_body(&body));
                    }
                }
            }
            return Err(format!(
                "Remote server returned HTTP {} for url={}{}",
                status.as_u16(),
                truncate_url(&url),
                detail
            ));
        }
        serde_json::from_str::<SyncExchangeResponse>(&body)
            .map_err(|e| format!("Could not parse sync response from {url}: {e}"))
    }

    pub async fn check_connection(&self, base_url: &str, api_key: &str) -> bool {
        let ping_url = format!("{}/api/sync/ping", base_url.trim_end_matches('/'));
        info!("Testing connection to {}", ping_url);
        let response = self
            .client
            .get(&ping_url)
            .header("X-JMedia-Sync-Key", api_key)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        match response {
            Ok(resp) => {
                if resp.status().as_u16() == 200 {
                    info!("Connection test succeeded for {}", ping_url);
                    true
                } else {
                    info!(
                        "Connection test to {} returned HTTP {}",
                        ping_url,
                        resp.status().as_u16()
                    );
                    false
                }
            }
            Err(e) => {
                let text = e.to_string();
                let lower = text.to_lowercase();
                if e.is_timeout() {
                    error!(
                        "Connection test failed — timed out after {}s: {}",
                        CONNECT_TIMEOUT_SECONDS, ping_url
                    );
                } else if lower.contains("dns")
                    || lower.contains("lookup")
                    || lower.contains("name or service")
                    || lower.contains("resolve")
                {
                    error!(
                        "Connection test failed — unknown host: {} ({})",
                        ping_url, text
                    );
                } else if e.is_connect() && !lower.contains("tls") && !lower.contains("ssl") {
                    error!(
                        "Connection test failed — connection refused: {} ({})",
                        ping_url, text
                    );
                } else if lower.contains("tls")
                    || lower.contains("ssl")
                    || lower.contains("certificate")
                {
                    error!(
                        "Connection test failed — SSL/TLS error: {} ({})",
                        ping_url, text
                    );
                } else {
                    error!("Connection test failed for {}: {}", ping_url, text);
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_matches_java_helpers() {
        assert_eq!(truncate_body("short"), "short");
        let long = "x".repeat(210);
        let truncated = truncate_body(&long);
        assert_eq!(truncated.chars().count(), 203);
        assert!(truncated.ends_with("..."));
        assert_eq!(
            truncate_url("http://host/api/sync/exchange?x=1"),
            "http://host/api/sync/exchange"
        );
        let long_url = format!("http://host/{}", "a".repeat(120));
        assert_eq!(truncate_url(&long_url).chars().count(), 103);
    }
}
