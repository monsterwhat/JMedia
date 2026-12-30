//! JMedia application network throughput sampler.
//!
//! Counts only bytes that pass through this server's own HTTP layer (request
//! bodies as download/receive, response bodies as upload/send) rather than the
//! host's `/proc/net/dev` interface counters, so the Activity board reports
//! JMedia's traffic even when other processes use the network. The middleware
//! in `middleware::track_app_network` records bytes as bodies are streamed;
//! every 5 seconds the sampler turns those totals into a rate snapshot.
//!
//! Wired into `/api/admin/activity` via `activity_snapshot` calling
//! [`snapshot`], and sampled by `scheduled_tasks::spawn_all`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::warn;

pub const SAMPLE_INTERVAL_SECS: u64 = 5;
const MIN_ELAPSED_MS: i64 = 500;

static SHARED: OnceLock<NetworkStatsService> = OnceLock::new();
static RECORDED_RX: AtomicU64 = AtomicU64::new(0);
static RECORDED_TX: AtomicU64 = AtomicU64::new(0);

/// Bytes received by JMedia in request bodies (downloads from the app's
/// perspective, matching the `downloadTotalBytes` snapshot key).
pub fn record_download_bytes(bytes: u64) {
    if bytes > 0 {
        RECORDED_RX.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Bytes sent by JMedia in response bodies.
pub fn record_upload_bytes(bytes: u64) {
    if bytes > 0 {
        RECORDED_TX.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct NetworkState {
    last_rx: u64,
    last_tx: u64,
    last_sample_at: i64,
    rx_bps: i64,
    tx_bps: i64,
    total_rx: u64,
    total_tx: u64,
    primed: bool,
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => {
            warn!("NetworkStatsService: system clock before UNIX epoch: {}", e);
            0
        }
    }
}

pub struct NetworkStatsService {
    state: Mutex<NetworkState>,
}

impl Default for NetworkStatsService {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkStatsService {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(NetworkState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NetworkState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                warn!("NetworkStatsService: state mutex poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    fn apply_totals(&self, rx: u64, tx: u64, now: i64) {
        let mut state = self.lock();
        if state.primed {
            let elapsed = now.saturating_sub(state.last_sample_at);
            if elapsed >= MIN_ELAPSED_MS {
                let rx_delta = i128::from(rx).saturating_sub(i128::from(state.last_rx));
                let tx_delta = i128::from(tx).saturating_sub(i128::from(state.last_tx));
                let rx_bps = (rx_delta.saturating_mul(1000) / i128::from(elapsed)).max(0);
                let tx_bps = (tx_delta.saturating_mul(1000) / i128::from(elapsed)).max(0);
                state.rx_bps = i64::try_from(rx_bps).unwrap_or(i64::MAX);
                state.tx_bps = i64::try_from(tx_bps).unwrap_or(i64::MAX);
            }
        }
        state.last_rx = rx;
        state.last_tx = tx;
        state.last_sample_at = now;
        state.total_rx = rx;
        state.total_tx = tx;
        state.primed = true;
    }

    async fn sample(&self) {
        let rx = RECORDED_RX.load(Ordering::Relaxed);
        let tx = RECORDED_TX.load(Ordering::Relaxed);
        self.apply_totals(rx, tx, now_ms());
    }

    pub fn snapshot(&self) -> Value {
        let state = *self.lock();
        json!({
            "uploadBps": if state.primed { json!(state.tx_bps) } else { Value::Null },
            "downloadBps": if state.primed { json!(state.rx_bps) } else { Value::Null },
            "uploadTotalBytes": if state.primed { json!(state.total_tx) } else { Value::Null },
            "downloadTotalBytes": if state.primed { json!(state.total_rx) } else { Value::Null },
            "sampledAt": state.last_sample_at,
        })
    }
}

fn shared() -> &'static NetworkStatsService {
    SHARED.get_or_init(NetworkStatsService::new)
}

/// Process-wide application network throughput snapshot (`uploadBps`,
/// `downloadBps`, `uploadTotalBytes`, `downloadTotalBytes`, `sampledAt`).
pub fn snapshot() -> Value {
    shared().snapshot()
}

/// Run one sampler tick against the shared service.
pub async fn sample_once() {
    shared().sample().await;
}

/// Spawn the 5-second sampler loop (first sample after one interval).
pub fn spawn() -> JoinHandle<()> {
    let service = shared();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(SAMPLE_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticker.tick().await; // consume immediate first tick
        loop {
            ticker.tick().await;
            service.sample().await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_totals_priming_and_rate_math_matches_java() {
        let svc = NetworkStatsService::new();
        assert_eq!(svc.snapshot()["uploadBps"], Value::Null);
        assert_eq!(svc.snapshot()["sampledAt"], json!(0));

        svc.apply_totals(1_000, 500, 10_000);
        assert_eq!(svc.snapshot()["uploadTotalBytes"], json!(500));
        assert_eq!(svc.snapshot()["downloadTotalBytes"], json!(1_000));
        assert_eq!(svc.snapshot()["uploadBps"], json!(0));
        assert_eq!(svc.snapshot()["downloadBps"], json!(0));
        assert_eq!(svc.snapshot()["sampledAt"], json!(10_000));

        // 1000ms elapsed, +2000 rx, +1000 tx -> 2000 Bps / 1000 Bps.
        svc.apply_totals(3_000, 1_500, 11_000);
        assert_eq!(svc.snapshot()["downloadBps"], json!(2000));
        assert_eq!(svc.snapshot()["uploadBps"], json!(1000));

        // < 500ms elapsed: rates keep previous values but totals update.
        svc.apply_totals(4_000, 2_000, 11_200);
        assert_eq!(svc.snapshot()["downloadBps"], json!(2000));
        assert_eq!(svc.snapshot()["uploadBps"], json!(1000));
        assert_eq!(svc.snapshot()["downloadTotalBytes"], json!(4_000));

        // Counter reset clamps negative deltas to zero.
        svc.apply_totals(10, 5, 12_000);
        assert_eq!(svc.snapshot()["downloadBps"], json!(0));
        assert_eq!(svc.snapshot()["uploadBps"], json!(0));
    }

    #[test]
    fn recorded_bytes_accumulate_for_next_sample() {
        let before_rx = RECORDED_RX.load(Ordering::Relaxed);
        let before_tx = RECORDED_TX.load(Ordering::Relaxed);
        record_download_bytes(120);
        record_upload_bytes(340);
        assert!(RECORDED_RX.load(Ordering::Relaxed) >= before_rx + 120);
        assert!(RECORDED_TX.load(Ordering::Relaxed) >= before_tx + 340);
    }
}
