//! Standardization API + asset rename queue processor.
//!
//! Port of `API/Rest/StandardizationApi.java` + `Services/RenameQueueProcessor.java`:
//!  - `POST /api/standardize/start`
//!  - `GET  /api/standardize/status`
//!  - `POST /api/standardize/queue/{videoId}`
//!  - `POST /api/standardize/clear`
//!
//! The queue renames thumbnail/storyboard assets to their canonical
//! `MediaPathResolver` names (based on external ids / title metadata) using
//! `ThumbnailService::rename_for_external_ids` and
//! `rename_storyboard_for_external_ids`. Like Java's `RenameQueueProcessor`,
//! all videos are queued once at startup and the queue is processed by a
//! single background Tokio task.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::response::Response;
use jmedia_db::video_repo;
use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tracing::{debug, error, info};

use crate::AppState;
use crate::http::ok;
use crate::thumbnails::ThumbnailService;

#[derive(Default)]
struct QueueState {
    queue: VecDeque<i64>,
    queued_count: u64,
    processed_count: u64,
}

/// `RenameQueueProcessor.getStatus` shape (`StandardizationApi.getStatus`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StandardizationStatus {
    pub queue_size: usize,
    pub queued_count: u64,
    pub processed_count: u64,
    pub is_busy: bool,
}

pub struct StandardizationQueue {
    state: Mutex<QueueState>,
    wake: Notify,
}

impl StandardizationQueue {
    /// Creates the queue and spawns its single background worker.
    /// The caller is responsible for the initial `enqueue_all` pass at startup
    /// (mirrors `RenameQueueProcessor.@PostConstruct`).
    pub fn spawn(pool: SqlitePool, thumbs: Arc<ThumbnailService>) -> Arc<Self> {
        let queue = Arc::new(Self {
            state: Mutex::new(QueueState::default()),
            wake: Notify::new(),
        });
        info!("RenameQueueProcessor started");
        let worker = queue.clone();
        tokio::spawn(async move {
            info!("Starting rename queue processing");
            worker.run_worker(pool, thumbs).await;
        });
        queue
    }

    async fn run_worker(self: Arc<Self>, pool: SqlitePool, thumbs: Arc<ThumbnailService>) {
        loop {
            let next = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.queue.pop_front()
            };
            let Some(video_id) = next else {
                // No work yet: wait for a wake-up or poll again in 5 seconds
                // (Java's `renameQueue.poll(5, SECONDS)` loop).
                let _ = tokio::time::timeout(Duration::from_secs(5), self.wake.notified()).await;
                continue;
            };
            thumbs.rename_for_external_ids(&pool, video_id).await;
            thumbs
                .rename_storyboard_for_external_ids(&pool, video_id)
                .await;
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.processed_count += 1;
        }
    }

    pub fn enqueue(&self, video_id: i64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.push_back(video_id);
            st.queued_count += 1;
        }
        self.wake.notify_one();
        debug!("Queued video {} for asset renaming", video_id);
    }

    /// `queueAllVideos`: appends every video row to the queue and logs the count
    /// (DB errors are logged, never propagated — the endpoint still succeeds).
    pub async fn enqueue_all(&self, pool: &SqlitePool) {
        match video_repo::list_all_videos(pool).await {
            Ok(videos) => {
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    for video in &videos {
                        st.queue.push_back(video.id);
                        st.queued_count += 1;
                    }
                }
                self.wake.notify_one();
                info!(
                    "Queued {} videos for asset renaming standardization",
                    videos.len()
                );
            }
            Err(e) => error!("Error queueing all videos for renaming: {}", e),
        }
    }

    pub fn clear(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.clear();
            st.queued_count = 0;
            st.processed_count = 0;
        }
        info!("Cleared rename queue");
    }

    pub fn status(&self) -> StandardizationStatus {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        StandardizationStatus {
            queue_size: st.queue.len(),
            queued_count: st.queued_count,
            processed_count: st.processed_count,
            is_busy: !st.queue.is_empty(),
        }
    }
}

// ---------------------------------------------------------------- handlers

/// `POST /api/standardize/start`
pub async fn start_standardization(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    info!("Manual standardization requested");
    state.standardize.enqueue_all(&state.video_db).await;
    ok(serde_json::json!("Standardization queued for all videos"))
}

/// `GET /api/standardize/status`
pub async fn get_status(State(state): State<AppState>) -> Response {
    ok(state.standardize.status())
}

/// `POST /api/standardize/queue/{videoId}`
pub async fn queue_video(
    State(state): State<AppState>,
    Path(video_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    state.standardize.enqueue(video_id);
    ok(serde_json::json!("Video queued for standardization"))
}

/// `POST /api/standardize/clear`
pub async fn clear_queue(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(resp) = crate::http::require_content_type(&headers, "application/json") {
        return resp;
    }
    state.standardize.clear();
    ok(serde_json::json!("Standardization queue cleared"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_queue() -> StandardizationQueue {
        StandardizationQueue {
            state: Mutex::new(QueueState::default()),
            wake: Notify::new(),
        }
    }

    #[test]
    fn queue_tracks_pending_items_and_counts() {
        let q = test_queue();
        let s = q.status();
        assert_eq!(s.queue_size, 0);
        assert_eq!(s.queued_count, 0);
        assert_eq!(s.processed_count, 0);
        assert!(!s.is_busy);

        q.enqueue(10);
        q.enqueue(20);
        let s = q.status();
        assert_eq!(s.queue_size, 2);
        assert_eq!(s.queued_count, 2);
        assert!(s.is_busy);
        {
            let mut st = q.state.lock().unwrap();
            assert_eq!(st.queue.pop_front(), Some(10));
            assert_eq!(st.queue.pop_front(), Some(20));
            assert_eq!(st.queue.pop_front(), None);
        }
        let s = q.status();
        assert_eq!(s.queue_size, 0);
        assert!(!s.is_busy);
    }

    #[test]
    fn clear_resets_queue_and_counters() {
        let q = test_queue();
        q.enqueue(1);
        q.enqueue(2);
        {
            let mut st = q.state.lock().unwrap();
            st.processed_count = 5;
        }
        q.clear();
        let s = q.status();
        assert_eq!(s.queue_size, 0);
        assert_eq!(s.queued_count, 0);
        assert_eq!(s.processed_count, 0);
        assert!(!s.is_busy);
    }
}
