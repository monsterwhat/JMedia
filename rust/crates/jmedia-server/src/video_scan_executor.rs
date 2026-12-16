//! Port of `Services/VideoScanExecutor.java` + the `videoScanThreads` lookup from
//! `PoolSizeResolver.resolve(configured, max(2, cores / 2))`.
//!
//! Java uses a lazily created unbounded virtual-thread executor and re-reads the
//! `videoScanThreads` setting on every `isDisabled()` call. The scanner itself
//! lives in `jmedia_video::scanner` and checks the same tri-state setting live
//! through [`scanner::is_video_scan_disabled`], so every scan entry point
//! (HTTP endpoints, settings scan, import, startup resume) honors the disabled
//! switch with Java's exact aborted log message.
//!
//! `VideoScanExecutor` keeps the executor lifecycle semantics (lazy creation,
//! exact `IllegalStateException` message when disabled, `reconfigure()` dropping
//! the old generation, `shutdown()` waiting up to 10 s before aborting remaining
//! tasks). A process-wide instance mirrors the `@ApplicationScoped` CDI bean so
//! `settings_extra_api` can call `reconfigure()` without changing `AppState`.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::AppState;

/// Exact Java `IllegalStateException` message from `VideoScanExecutor.getExecutor()`.
pub const DISABLED_MESSAGE: &str =
    "Video scanning is disabled in system settings (videoScanThreads)";

pub const THREADS_OFF: i64 = -1;
pub const THREADS_AUTO: i64 = 0;

fn lock_tasks(lock: &Mutex<JoinSet<()>>) -> MutexGuard<'_, JoinSet<()>> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("VideoScanExecutor: task set lock poisoned; recovering");
            poisoned.into_inner()
        }
    }
}

fn lock_slot(
    lock: &Mutex<Option<Arc<ScanExecutorInstance>>>,
) -> MutexGuard<'_, Option<Arc<ScanExecutorInstance>>> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("VideoScanExecutor: executor slot lock poisoned; recovering");
            poisoned.into_inner()
        }
    }
}

/// A lazily-created executor generation. Mirrors Java's `ExecutorService` slot
/// created by `getExecutor()` and replaced by `reconfigure()`/`shutdown()`.
pub struct ScanExecutorInstance {
    id: u64,
    cancelled: CancellationToken,
    tasks: Mutex<JoinSet<()>>,
}

impl ScanExecutorInstance {
    fn new(id: u64) -> Self {
        Self {
            id,
            cancelled: CancellationToken::new(),
            tasks: Mutex::new(JoinSet::new()),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_shutdown(&self) -> bool {
        self.cancelled.is_cancelled()
    }

    /// Submit a task on this executor generation. Cancelling the generation
    /// stops it cooperatively; `reconfigure`/`shutdown` then drains/aborts it.
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let token = self.cancelled.clone();
        let mut tasks = lock_tasks(&self.tasks);
        tasks.spawn(async move {
            tokio::select! {
                _ = token.cancelled() => {}
                _ = future => {}
            }
        });
    }

    /// Java `reconfigure()`: mark the old executor shut down, await termination
    /// for up to 10 seconds, then force-cancel the remainder.
    async fn terminate(&self) {
        self.cancelled.cancel();
        let mut tasks = {
            let mut guard = lock_tasks(&self.tasks);
            let mut taken = JoinSet::new();
            std::mem::swap(&mut *guard, &mut taken);
            taken
        };
        if tasks.is_empty() {
            return;
        }
        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            warn!(
                "VideoScanExecutor: executor {} did not terminate within 10s; cancelling remaining tasks",
                self.id
            );
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }
    }
}

/// Server-side `VideoScanExecutor` state.
pub struct VideoScanExecutor {
    executor_ref: Mutex<Option<Arc<ScanExecutorInstance>>>,
    next_id: AtomicU64,
}

impl Default for VideoScanExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoScanExecutor {
    pub fn new() -> Self {
        Self {
            executor_ref: Mutex::new(None),
            next_id: AtomicU64::new(0),
        }
    }

    /// `VideoScanExecutor.autoSize()` = `max(2, availableProcessors / 2)`.
    pub fn auto_size_for(cores: usize) -> usize {
        jmedia_video::scanner::auto_scan_threads_for(cores)
    }

    pub fn auto_size() -> usize {
        jmedia_video::scanner::auto_scan_threads()
    }

    /// `PoolSizeResolver.resolve(videoScanThreads, autoSize)` tri-state.
    pub fn resolve_threads(configured: Option<i64>, auto_size: usize) -> usize {
        jmedia_video::scanner::resolve_scan_threads(configured, auto_size)
    }

    /// Live `resolveThreads()`: read settings, falling back to auto on error.
    pub async fn threads_for_state(&self, state: &AppState) -> usize {
        register_scan_gate(state);
        jmedia_video::scanner::resolve_video_scan_threads(
            &state.settings,
            &state.config.default_music_path,
            &state.config.default_video_path,
        )
        .await
    }

    /// Live `VideoScanExecutor.isDisabled()`.
    pub async fn is_disabled(&self, state: &AppState) -> bool {
        self.threads_for_state(state).await == 0
    }

    /// Java `getExecutor()`: return the cached executor; only check disabled
    /// when lazily creating a new one, throwing the exact Java message.
    pub async fn get_executor(
        &self,
        state: &AppState,
    ) -> Result<Arc<ScanExecutorInstance>, String> {
        let existing = {
            let guard = lock_slot(&self.executor_ref);
            guard.as_ref().map(Arc::clone)
        };
        if let Some(existing) = existing {
            return Ok(existing);
        }
        if self.is_disabled(state).await {
            return Err(DISABLED_MESSAGE.to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let candidate = Arc::new(ScanExecutorInstance::new(id));
        let mut guard = lock_slot(&self.executor_ref);
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        *guard = Some(Arc::clone(&candidate));
        Ok(candidate)
    }

    /// Java `reconfigure()`: drop the cached executor and shut down its old
    /// generation (draining tasks for up to 10 s asynchronously).
    pub fn reconfigure(&self) -> Option<u64> {
        let old = {
            let mut guard = lock_slot(&self.executor_ref);
            guard.take()
        };
        let old = old?;
        let id = old.id;
        old.cancelled.cancel();
        debug!(
            "VideoScanExecutor: shutting down executor generation {}",
            id
        );
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                old.terminate().await;
            });
        }
        Some(id)
    }

    /// Java `@PreDestroy shutdown()` -> `reconfigure()`, awaiting termination.
    pub async fn shutdown(&self) {
        let old = {
            let mut guard = lock_slot(&self.executor_ref);
            guard.take()
        };
        if let Some(old) = old {
            debug!(
                "VideoScanExecutor: shutting down executor generation {} at exit",
                old.id
            );
            old.terminate().await;
        }
    }
}

static GLOBAL_EXECUTOR: OnceLock<VideoScanExecutor> = OnceLock::new();

/// Process-wide `VideoScanExecutor` (`@ApplicationScoped` bean).
pub fn global() -> &'static VideoScanExecutor {
    GLOBAL_EXECUTOR.get_or_init(VideoScanExecutor::new)
}

/// Register the settings database used by the scanner's live disabled check.
pub fn register_scan_gate(state: &AppState) {
    jmedia_video::scanner::configure_scan_gate(
        state.settings.clone(),
        state.config.default_music_path.clone(),
        state.config.default_video_path.clone(),
    );
}

/// Free helper: live `isDisabled()` for a given `AppState`.
pub async fn is_disabled(state: &AppState) -> bool {
    global().is_disabled(state).await
}

/// Free helper: live resolved thread count for a given `AppState`.
pub async fn resolve_threads(state: &AppState) -> usize {
    global().threads_for_state(state).await
}

/// Free helper: Java `getExecutor()` (exact disabled error).
pub async fn get_executor(state: &AppState) -> Result<Arc<ScanExecutorInstance>, String> {
    global().get_executor(state).await
}

/// Free helper for `settings_extra_api::set_system_performance` when
/// `videoScanThreads` changes: drops the cached executor generation. The next
/// scan reads the new setting live.
pub fn reconfigure() {
    let old = global().reconfigure();
    if let Some(id) = old {
        debug!("VideoScanExecutor reconfigured; retired generation {}", id);
    }
}

/// Free helper for graceful shutdown in `main`.
pub async fn shutdown() {
    global().shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_size_and_tri_state_resolution_match_java() {
        assert_eq!(VideoScanExecutor::auto_size_for(1), 2);
        assert_eq!(VideoScanExecutor::auto_size_for(2), 2);
        assert_eq!(VideoScanExecutor::auto_size_for(4), 2);
        assert_eq!(VideoScanExecutor::auto_size_for(8), 4);
        assert_eq!(VideoScanExecutor::auto_size_for(16), 8);
        assert_eq!(VideoScanExecutor::resolve_threads(None, 4), 4);
        assert_eq!(VideoScanExecutor::resolve_threads(Some(THREADS_AUTO), 4), 4);
        assert_eq!(VideoScanExecutor::resolve_threads(Some(THREADS_OFF), 4), 0);
        assert_eq!(VideoScanExecutor::resolve_threads(Some(-7), 4), 0);
        assert_eq!(VideoScanExecutor::resolve_threads(Some(3), 4), 3);
    }

    #[test]
    fn disabled_message_blocks_java_text() {
        assert_eq!(
            DISABLED_MESSAGE,
            "Video scanning is disabled in system settings (videoScanThreads)"
        );
    }

    #[test]
    fn reconfigure_with_no_cached_executor_is_noop() {
        let executor = VideoScanExecutor::new();
        assert_eq!(executor.reconfigure(), None);
    }

    #[tokio::test]
    async fn executor_generation_cancels_tasks_on_terminate() {
        let instance = ScanExecutorInstance::new(7);
        instance.spawn(async {
            std::future::pending::<()>().await;
        });
        assert_eq!(instance.id(), 7);
        assert!(!instance.is_shutdown());
        tokio::time::timeout(Duration::from_secs(2), instance.terminate())
            .await
            .expect("terminate should finish promptly");
        assert!(instance.is_shutdown());
    }
}
