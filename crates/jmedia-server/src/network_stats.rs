//! Host network throughput sampler (port of `Services/NetworkStatsService.java`).
//!
//! Samples `/proc/net/dev` on Linux and `GetIfTable2` on Windows every 5
//! seconds, summing only physical interfaces (`en*`, `eth*`, `wl*`, `ww*` on
//! Linux; up hardware non-loopback interfaces on Windows) to avoid double
//! counting bridges, veth, WireGuard and loopback.
//!
//! Wired into `/api/admin/activity` via `activity_snapshot` calling
//! [`snapshot`], and sampled by `scheduled_tasks::spawn_all`.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

pub const SAMPLE_INTERVAL_SECS: u64 = 5;
const MIN_ELAPSED_MS: i64 = 500;

static SHARED: OnceLock<NetworkStatsService> = OnceLock::new();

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

fn is_physical(iface: &str) -> bool {
    iface.starts_with("en")
        || iface.starts_with("eth")
        || iface.starts_with("wl")
        || iface.starts_with("ww")
}

/// Sum `[rx, tx]` over physical interfaces from `/proc/net/dev` content.
/// Returns `None` when any physical interface line is malformed (Java catches
/// the `NumberFormatException` and treats the whole read as unavailable).
pub fn parse_proc_net_dev(content: &str) -> Option<(u64, u64)> {
    let mut rx_total: u64 = 0;
    let mut tx_total: u64 = 0;
    for line in content.lines() {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let iface = line[..colon].trim();
        if !is_physical(iface) {
            continue;
        }
        let fields: Vec<&str> = line[colon + 1..].split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        let rx: u64 = fields[0].parse().ok()?;
        let tx: u64 = fields[8].parse().ok()?;
        rx_total = rx_total.saturating_add(rx);
        tx_total = tx_total.saturating_add(tx);
    }
    Some((rx_total, tx_total))
}

#[cfg(not(windows))]
async fn read_interface_totals() -> Option<(u64, u64)> {
    let content = match tokio::fs::read_to_string("/proc/net/dev").await {
        Ok(content) => content,
        Err(e) => {
            debug!("Could not read /proc/net/dev: {}", e);
            return None;
        }
    };
    match parse_proc_net_dev(&content) {
        Some(totals) => Some(totals),
        None => {
            debug!("Could not parse /proc/net/dev");
            None
        }
    }
}

#[cfg(windows)]
async fn read_interface_totals() -> Option<(u64, u64)> {
    match tokio::task::spawn_blocking(windows_network_totals).await {
        Ok(totals) => totals,
        Err(e) => {
            warn!("NetworkStatsService: interface totals task failed: {}", e);
            None
        }
    }
}

#[cfg(windows)]
fn windows_network_totals() -> Option<(u64, u64)> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TABLE2,
    };

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // ERROR_SUCCESS == 0
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 || table.is_null() {
        debug!("GetIfTable2 failed with status {}", status);
        return None;
    }
    let mut rx_total: u64 = 0;
    let mut tx_total: u64 = 0;
    unsafe {
        let count = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), count);
        for row in rows {
            // IfOperStatusUp == 1, IF_TYPE_SOFTWARE_LOOPBACK == 24,
            // InterfaceAndOperStatusFlags.HardwareInterface is bit 0.
            if row.OperStatus != 1 || row.Type == 24 {
                continue;
            }
            if (row.InterfaceAndOperStatusFlags._bitfield & 0x01) == 0 {
                continue;
            }
            rx_total = rx_total.saturating_add(row.InOctets);
            tx_total = tx_total.saturating_add(row.OutOctets);
        }
        FreeMibTable(table as *const _);
        Some((rx_total, tx_total))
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
        let Some((rx, tx)) = read_interface_totals().await else {
            debug!("Network interface totals unavailable on this host");
            return;
        };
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

/// Process-wide network throughput snapshot (`uploadBps`, `downloadBps`,
/// `uploadTotalBytes`, `downloadTotalBytes`, `sampledAt`).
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
    fn parses_proc_net_dev_sums_only_physical_interfaces() {
        let sample = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0
  eth0: 500 5 0 0 0 0 0 0 700 7 0 0 0 0 0 0
  enp3s0: 300 3 0 0 0 0 0 0 200 2 0 0 0 0 0 0
  wlan0: 100 1 0 0 0 0 0 0 50 1 0 0 0 0 0 0
docker0: 999 9 0 0 0 0 0 0 999 9 0 0 0 0 0 0
   ww0: 1 0 0 0 0 0 0 0 2 0 0 0 0 0 0 0
";
        assert_eq!(parse_proc_net_dev(sample), Some((901, 952)));
    }

    #[test]
    fn malformed_physical_interface_returns_none() {
        let sample = "  eth0: notanumber 0 0 0 0 0 0 5 0 0 0 0 0 0 0 0\n";
        assert_eq!(parse_proc_net_dev(sample), None);
        let short = "  eth0: 1 2 3\n";
        assert_eq!(parse_proc_net_dev(short), Some((0, 0)));
        assert_eq!(parse_proc_net_dev(""), Some((0, 0)));
    }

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
}
