//! Background stream status checker (port of `Services/StreamCheckerService.java`).

use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use jmedia_db::iptv_repo::{self, LiveChannelRow};
use jmedia_db::settings_repo;
use reqwest::Method;
use tracing::{debug, info, warn};

use crate::AppState;
use crate::live_groups;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_CONCURRENT_PROBES: usize = 32;

fn auto_size() -> i64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    (cores / 2).max(2)
}

fn resolve_threads(configured: Option<i64>) -> i64 {
    match configured {
        None | Some(0) => auto_size(),
        Some(n) if n < 0 => 0,
        Some(n) => n,
    }
}

async fn is_disabled(state: &AppState) -> bool {
    match settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(s) => resolve_threads(s.stream_check_threads) <= 0,
        Err(e) => {
            warn!(
                "Stream checker: could not load settings; using auto thread size: {}",
                e
            );
            false
        }
    }
}

enum Probe {
    Status(&'static str),
    Retry,
    NetworkError,
}

async fn probe(client: &reqwest::Client, url: &str, method: Method, range: Option<&str>) -> Probe {
    if reqwest::Url::parse(url).is_err() {
        return Probe::Status("dead");
    }
    let mut req = if method == Method::HEAD {
        client.head(url)
    } else {
        client.get(url)
    };
    if let Some(range) = range {
        req = req.header(reqwest::header::RANGE, range);
    }
    match req.send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            // Live streams never reach EOF: read nothing, close immediately.
            drop(resp);
            match code {
                200 | 206 => Probe::Status("working"),
                403 | 404 | 410 => Probe::Status("dead"),
                _ => Probe::Retry,
            }
        }
        Err(e) => {
            debug!("[StreamChecker] probe network error for host: {}", e);
            Probe::NetworkError
        }
    }
}

async fn check_url(client: &reqwest::Client, url: &str) -> Option<&'static str> {
    let url = url.trim();
    if url.is_empty() {
        return Some("dead");
    }
    let head = probe(client, url, Method::HEAD, None).await;
    let status = match head {
        Probe::Retry => probe(client, url, Method::GET, Some("bytes=0-255")).await,
        other => other,
    };
    match status {
        Probe::Status(s) => Some(s),
        Probe::Retry | Probe::NetworkError => {
            if reqwest::Url::parse(url).is_err() {
                Some("dead")
            } else {
                None
            }
        }
    }
}

async fn probe_channel(
    state: &AppState,
    client: &reqwest::Client,
    ch: &LiveChannelRow,
) -> &'static str {
    let url = ch.stream_url.as_deref().unwrap_or("");
    let mut status = if url.trim().is_empty() {
        Some("dead")
    } else {
        check_url(client, url).await
    };
    if status.is_none() {
        tokio::time::sleep(RETRY_DELAY).await;
        status = if url.trim().is_empty() {
            Some("dead")
        } else {
            check_url(client, url).await
        };
    }
    let Some(st) = status else {
        if let Err(e) = iptv_repo::touch_channel_last_checked(&state.video_db, ch.id).await {
            warn!(
                "[StreamChecker] Could not bump lastChecked for channel {}: {}",
                ch.id, e
            );
        }
        return "unchecked";
    };
    let was_visible = ch.stream_status.as_deref() != Some("dead");
    let now_visible = st != "dead";
    if let Err(e) = iptv_repo::update_channel_status(&state.video_db, ch.id, st).await {
        warn!(
            "[StreamChecker] Could not store stream status '{}' for channel {}: {}",
            st, ch.id, e
        );
        return "unchecked";
    }
    if was_visible != now_visible {
        live_groups::invalidate_categories();
    }
    st
}

/// Probe every live channel once, updating statuses with up to 32 probes in flight.
pub async fn check_all_channels(state: AppState) {
    let channels = match iptv_repo::find_all_channels(&state.video_db).await {
        Ok(c) => c,
        Err(e) => {
            warn!("Stream checker: could not load channels: {}", e);
            return;
        }
    };
    if channels.is_empty() {
        info!("Stream checker: no channels found");
        return;
    }
    info!("Stream checker: checking {} channels", channels.len());
    if is_disabled(&state).await {
        info!(
            "Stream checker: disabled in system settings (streamCheckThreads), skipping {} channels",
            channels.len()
        );
        return;
    }
    let client = match reqwest::Client::builder()
        .connect_timeout(CHECK_TIMEOUT)
        .timeout(CHECK_TIMEOUT)
        // Java's HttpClient.Redirect.NORMAL follows redirects except an
        // HTTPS -> HTTP downgrade; reqwest's limited() follows everything.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last()
                && prev.scheme() == "https"
                && attempt.url().scheme() == "http"
            {
                return attempt.stop();
            }
            attempt.follow()
        }))
        // Probes hit tens of thousands of mostly unique channel URLs; retaining
        // idle keep-alive sockets can exhaust the process FD limit.
        .pool_max_idle_per_host(0)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Stream checker: could not build HTTP client: {}", e);
            return;
        }
    };
    let total = channels.len();
    let started = Instant::now();
    let mut working = 0usize;
    let mut dead = 0usize;
    let mut unchecked = 0usize;
    let mut processed = 0usize;
    let mut stream = stream::iter(channels.into_iter().map(|ch| {
        let state = state.clone();
        let client = client.clone();
        async move { probe_channel(&state, &client, &ch).await }
    }))
    .buffer_unordered(MAX_CONCURRENT_PROBES);
    while let Some(status) = stream.next().await {
        match status {
            "working" => working += 1,
            "dead" => dead += 1,
            _ => unchecked += 1,
        }
        processed += 1;
        if processed.is_multiple_of(100) {
            info!(
                "Stream check: processed {} / {} channels...",
                processed, total
            );
        }
    }
    let elapsed = started.elapsed().as_secs();
    info!(
        "Stream check completed in {}s - {} working, {} dead, {} unchecked out of {}",
        elapsed, working, dead, unchecked, total
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tri_state_thread_resolution() {
        assert!(resolve_threads(Some(-1)) == 0);
        assert!(resolve_threads(Some(4)) == 4);
        assert!(resolve_threads(Some(0)) >= 2);
        assert!(resolve_threads(None) >= 2);
    }
}
