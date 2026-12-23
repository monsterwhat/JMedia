//! Video playback actor — port of `Controllers/VideoController.java`,
//! `Controllers/VideoQueueController.java`, `Services/ProfileSessionStateService.java`
//! and the server-side state parts of `API/WS/VideoSocket.java`.
//!
//! The playing browser is the source of truth for position/play state: the actor
//! records what clients report (`report_client_state`) and relays remote actions
//! (`seek`, `set-playing`, `next`, `previous`, `select-subtitle`, `select-audio`)
//! as explicit WS commands. Single actor task + mpsc channel, no locks across `.await`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jmedia_db::video_repo::{self, ProfileSessionState, VideoRow};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::config::Config;

const COMMAND_STALE_WINDOW: Duration = Duration::from_millis(2000);
const COMMAND_STALE_TOLERANCE: f64 = 1.5;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub enum VideoEvent {
    State {
        profile_id: Option<i64>,
        payload: Value,
    },
    Command {
        profile_id: Option<i64>,
        command_type: String,
        command_payload: Value,
    },
    LibraryUpdate,
}

#[derive(Clone)]
pub struct VideoHandle {
    tx: mpsc::Sender<VCmd>,
    events: broadcast::Sender<VideoEvent>,
}

type UnitReply = oneshot::Sender<Result<(), String>>;

enum VCmd {
    GetState {
        profile_id: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Select {
        profile_id: i64,
        video_id: i64,
        start_time: Option<f64>,
        reply: UnitReply,
    },
    Next {
        profile_id: i64,
        reply: UnitReply,
    },
    Previous {
        profile_id: i64,
        reply: UnitReply,
    },
    TogglePlay {
        profile_id: i64,
        reply: UnitReply,
    },
    ResumePlay {
        profile_id: i64,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    Pause {
        profile_id: i64,
        reply: UnitReply,
    },
    Seek {
        profile_id: i64,
        seconds: f64,
        reply: UnitReply,
    },
    Volume {
        profile_id: i64,
        level: f64,
        reply: UnitReply,
    },
    ReportClientState {
        profile_id: i64,
        video_id: i64,
        playing: bool,
        current_time: f64,
        reply: UnitReply,
    },
    ReportProgress {
        profile_id: i64,
        video_id: i64,
        seconds: f64,
        playing: bool,
        reply: UnitReply,
    },
    OnClientDisconnect {
        profile_id: i64,
        reply: UnitReply,
    },
    WsConnected {
        profile_id: i64,
    },
    WsDisconnected {
        profile_id: i64,
    },
    AddToQueue {
        profile_id: i64,
        video_ids: Vec<i64>,
        play_next: bool,
        reply: UnitReply,
    },
    RemoveFromQueue {
        profile_id: i64,
        video_id: i64,
        reply: UnitReply,
    },
    ClearQueue {
        profile_id: i64,
        reply: UnitReply,
    },
    PlayCollection {
        profile_id: i64,
        collection_id: i64,
        video_ids: Vec<i64>,
        start_index: usize,
        reply: UnitReply,
    },
    MoveInQueue {
        profile_id: i64,
        from: i32,
        to: i32,
        reply: UnitReply,
    },
    SkipToQueueIndex {
        profile_id: i64,
        index: i32,
        reply: UnitReply,
    },
    BroadcastCommand {
        profile_id: i64,
        command_type: String,
        payload: Value,
    },
    GetQueuePage {
        profile_id: i64,
        page: i64,
        limit: i64,
        reply: oneshot::Sender<Result<Value, String>>,
    },
}

impl VideoHandle {
    pub fn spawn(video_db: SqlitePool, _config: Arc<Config>) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let (events, _) = broadcast::channel(1024);
        let actor = VActor {
            pool: video_db,
            states: HashMap::new(),
            ws_counts: HashMap::new(),
            events: events.clone(),
        };
        tokio::spawn(actor.run(rx));
        Self { tx, events }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<VideoEvent> {
        self.events.subscribe()
    }

    async fn ask<R>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<R, String>>) -> VCmd,
    ) -> Result<R, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .await
            .map_err(|_| "Video controller unavailable".to_string())?;
        rx.await
            .map_err(|_| "Video controller dropped the request".to_string())?
    }

    async fn unit(&self, make: impl FnOnce(UnitReply) -> VCmd) -> Result<(), String> {
        self.ask(make).await
    }

    pub async fn get_state(&self, profile_id: i64) -> Result<Value, String> {
        self.ask(|reply| VCmd::GetState { profile_id, reply }).await
    }
    pub async fn select(
        &self,
        profile_id: i64,
        video_id: i64,
        start_time: Option<f64>,
    ) -> Result<(), String> {
        self.unit(|reply| VCmd::Select {
            profile_id,
            video_id,
            start_time,
            reply,
        })
        .await
    }
    pub async fn next(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::Next { profile_id, reply }).await
    }
    pub async fn previous(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::Previous { profile_id, reply })
            .await
    }
    pub async fn toggle_play(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::TogglePlay { profile_id, reply })
            .await
    }
    pub async fn resume_play(&self, profile_id: i64) -> Result<bool, String> {
        self.ask(|reply| VCmd::ResumePlay { profile_id, reply })
            .await
    }
    pub async fn pause(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::Pause { profile_id, reply }).await
    }
    pub async fn seek(&self, profile_id: i64, seconds: f64) -> Result<(), String> {
        self.unit(|reply| VCmd::Seek {
            profile_id,
            seconds,
            reply,
        })
        .await
    }
    pub async fn volume(&self, profile_id: i64, level: f64) -> Result<(), String> {
        self.unit(|reply| VCmd::Volume {
            profile_id,
            level,
            reply,
        })
        .await
    }
    pub async fn report_client_state(
        &self,
        profile_id: i64,
        video_id: i64,
        playing: bool,
        current_time: f64,
    ) -> Result<(), String> {
        self.unit(|reply| VCmd::ReportClientState {
            profile_id,
            video_id,
            playing,
            current_time,
            reply,
        })
        .await
    }
    pub async fn report_progress(
        &self,
        profile_id: i64,
        video_id: i64,
        seconds: f64,
        playing: bool,
    ) -> Result<(), String> {
        self.unit(|reply| VCmd::ReportProgress {
            profile_id,
            video_id,
            seconds,
            playing,
            reply,
        })
        .await
    }
    pub async fn on_client_disconnect(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::OnClientDisconnect { profile_id, reply })
            .await
    }
    pub fn ws_connected(&self, profile_id: i64) {
        let _ = self.tx.try_send(VCmd::WsConnected { profile_id });
    }
    pub fn ws_disconnected(&self, profile_id: i64) {
        let _ = self.tx.try_send(VCmd::WsDisconnected { profile_id });
    }
    pub async fn add_to_queue(
        &self,
        profile_id: i64,
        video_ids: Vec<i64>,
        play_next: bool,
    ) -> Result<(), String> {
        self.unit(|reply| VCmd::AddToQueue {
            profile_id,
            video_ids,
            play_next,
            reply,
        })
        .await
    }
    pub async fn remove_from_queue(&self, profile_id: i64, video_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::RemoveFromQueue {
            profile_id,
            video_id,
            reply,
        })
        .await
    }
    pub async fn clear_queue(&self, profile_id: i64) -> Result<(), String> {
        self.unit(|reply| VCmd::ClearQueue { profile_id, reply })
            .await
    }
    /// `POST /api/collections/{id}/play`: replace the cue with the collection's
    /// local video ids, jump to `start_index`, mark playing and remember the
    /// collection id on the session state.
    pub async fn play_collection(
        &self,
        profile_id: i64,
        collection_id: i64,
        video_ids: Vec<i64>,
        start_index: usize,
    ) -> Result<(), String> {
        self.unit(|reply| VCmd::PlayCollection {
            profile_id,
            collection_id,
            video_ids,
            start_index,
            reply,
        })
        .await
    }
    pub async fn move_in_queue(&self, profile_id: i64, from: i32, to: i32) -> Result<(), String> {
        self.unit(|reply| VCmd::MoveInQueue {
            profile_id,
            from,
            to,
            reply,
        })
        .await
    }
    pub async fn skip_to_queue_index(&self, profile_id: i64, index: i32) -> Result<(), String> {
        self.unit(|reply| VCmd::SkipToQueueIndex {
            profile_id,
            index,
            reply,
        })
        .await
    }
    pub async fn broadcast_command(&self, profile_id: i64, command_type: &str, payload: Value) {
        let _ = self
            .tx
            .send(VCmd::BroadcastCommand {
                profile_id,
                command_type: command_type.to_string(),
                payload,
            })
            .await;
    }
    pub async fn get_queue_page(
        &self,
        profile_id: i64,
        page: i64,
        limit: i64,
    ) -> Result<Value, String> {
        self.ask(|reply| VCmd::GetQueuePage {
            profile_id,
            page,
            limit,
            reply,
        })
        .await
    }
    pub fn library_updated(&self) {
        let _ = self.events.send(VideoEvent::LibraryUpdate);
    }
}

struct VActor {
    pool: SqlitePool,
    states: HashMap<i64, ProfileSessionState>,
    ws_counts: HashMap<i64, usize>,
    events: broadcast::Sender<VideoEvent>,
}

impl VActor {
    async fn run(mut self, mut rx: mpsc::Receiver<VCmd>) {
        while let Some(cmd) = rx.recv().await {
            self.handle(cmd).await;
        }
    }

    async fn handle(&mut self, cmd: VCmd) {
        match cmd {
            VCmd::GetState { profile_id, reply } => {
                let r = self
                    .get_state(profile_id)
                    .await
                    .map(|s| serde_json::to_value(&s).unwrap_or(Value::Null));
                let _ = reply.send(r);
            }
            VCmd::Select {
                profile_id,
                video_id,
                start_time,
                reply,
            } => {
                let _ = reply.send(self.select_video(video_id, start_time, profile_id).await);
            }
            VCmd::Next { profile_id, reply } => {
                let _ = reply.send(self.next(profile_id).await);
            }
            VCmd::Previous { profile_id, reply } => {
                let _ = reply.send(self.previous(profile_id).await);
            }
            VCmd::TogglePlay { profile_id, reply } => {
                let _ = reply.send(self.toggle_play(profile_id).await);
            }
            VCmd::ResumePlay { profile_id, reply } => {
                let r = self.resume_play(profile_id).await;
                let _ = reply.send(r);
            }
            VCmd::Pause { profile_id, reply } => {
                let _ = reply.send(self.pause(profile_id).await);
            }
            VCmd::Seek {
                profile_id,
                seconds,
                reply,
            } => {
                let _ = reply.send(self.set_seconds(seconds, profile_id).await);
            }
            VCmd::Volume {
                profile_id,
                level,
                reply,
            } => {
                let _ = reply.send(self.change_volume(level, profile_id).await);
            }
            VCmd::ReportClientState {
                profile_id,
                video_id,
                playing,
                current_time,
                reply,
            } => {
                let _ = reply.send(
                    self.report_client_state(profile_id, video_id, playing, current_time)
                        .await,
                );
            }
            VCmd::ReportProgress {
                profile_id,
                video_id,
                seconds,
                playing,
                reply,
            } => {
                let _ = reply.send(
                    self.report_progress(profile_id, video_id, seconds, playing)
                        .await,
                );
            }
            VCmd::OnClientDisconnect { profile_id, reply } => {
                let _ = reply.send(self.on_client_disconnect(profile_id).await);
            }
            VCmd::WsConnected { profile_id } => {
                *self.ws_counts.entry(profile_id).or_insert(0) += 1;
            }
            VCmd::WsDisconnected { profile_id } => {
                let remaining = {
                    let entry = self.ws_counts.entry(profile_id).or_insert(0);
                    *entry = entry.saturating_sub(1);
                    *entry
                };
                if remaining == 0 {
                    let _ = self.on_client_disconnect(profile_id).await;
                }
            }
            VCmd::AddToQueue {
                profile_id,
                video_ids,
                play_next,
                reply,
            } => {
                let _ = reply.send(self.add_to_queue(video_ids, play_next, profile_id).await);
            }
            VCmd::RemoveFromQueue {
                profile_id,
                video_id,
                reply,
            } => {
                let _ = reply.send(self.remove_from_queue(video_id, profile_id).await);
            }
            VCmd::ClearQueue { profile_id, reply } => {
                let _ = reply.send(self.clear_queue(profile_id).await);
            }
            VCmd::PlayCollection {
                profile_id,
                collection_id,
                video_ids,
                start_index,
                reply,
            } => {
                let _ = reply.send(
                    self.play_collection(profile_id, collection_id, video_ids, start_index)
                        .await,
                );
            }
            VCmd::MoveInQueue {
                profile_id,
                from,
                to,
                reply,
            } => {
                let _ = reply.send(self.move_in_queue(from, to, profile_id).await);
            }
            VCmd::SkipToQueueIndex {
                profile_id,
                index,
                reply,
            } => {
                let _ = reply.send(self.skip_to_queue_index(index, profile_id).await);
            }
            VCmd::BroadcastCommand {
                profile_id,
                command_type,
                payload,
            } => {
                self.emit_command(Some(profile_id), &command_type, payload);
            }
            VCmd::GetQueuePage {
                profile_id,
                page,
                limit,
                reply,
            } => {
                let r = self.get_queue_page(page, limit, profile_id).await;
                let _ = reply.send(r);
            }
        }
    }

    // ---------------------------------------------------------------- helpers

    async fn find_video(&self, id: i64) -> Option<VideoRow> {
        match video_repo::find_video(&self.pool, id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Video lookup failed for {}: {}", id, e);
                None
            }
        }
    }

    async fn get_state(&mut self, profile_id: i64) -> Result<ProfileSessionState, String> {
        if let Some(st) = self.states.get(&profile_id) {
            return Ok(st.clone());
        }
        let mut st = match video_repo::load_profile_session_state(&self.pool, profile_id).await {
            Ok(Some(st)) => st,
            Ok(None) => ProfileSessionState {
                profile_id: Some(profile_id),
                ..ProfileSessionState::default()
            },
            Err(e) => {
                tracing::error!(
                    "Failed to load video session state for profile {}: {}",
                    profile_id,
                    e
                );
                ProfileSessionState {
                    profile_id: Some(profile_id),
                    ..ProfileSessionState::default()
                }
            }
        };
        if st.profile_id.is_none() {
            st.profile_id = Some(profile_id);
        }
        self.states.insert(profile_id, st.clone());
        Ok(st)
    }

    fn emit_command(&self, profile_id: Option<i64>, command_type: &str, command_payload: Value) {
        let _ = self.events.send(VideoEvent::Command {
            profile_id,
            command_type: command_type.to_string(),
            command_payload,
        });
    }

    async fn update_state(
        &mut self,
        mut st: ProfileSessionState,
        should_broadcast: bool,
    ) -> Result<ProfileSessionState, String> {
        if let Err(e) = video_repo::save_profile_session_state(&self.pool, &mut st).await {
            tracing::error!(
                "Failed to save video session state for profile {:?}: {}",
                st.profile_id,
                e
            );
            return Err("Failed to persist playback state".to_string());
        }
        let pid = st.profile_id;
        if let Some(pid) = pid {
            self.states.insert(pid, st.clone());
        }
        if should_broadcast {
            let _ = self.events.send(VideoEvent::State {
                profile_id: st.profile_id,
                payload: serde_json::to_value(&st).unwrap_or(Value::Null),
            });
        }
        Ok(st)
    }

    fn is_report_stale(st: &ProfileSessionState, reported_time: f64) -> bool {
        st.last_update_time > 0
            && (now_ms() - st.last_update_time) < COMMAND_STALE_WINDOW.as_millis() as i64
            && (reported_time - st.current_time).abs() > COMMAND_STALE_TOLERANCE
    }

    fn send_seek_command(&self, seconds: f64, st: &ProfileSessionState) {
        self.emit_command(st.profile_id, "seek", json!({ "value": seconds }));
    }

    fn send_playing_command(&self, st: &ProfileSessionState) {
        self.emit_command(
            st.profile_id,
            "set-playing",
            json!({ "playing": st.playing }),
        );
    }

    // ---------------------------------------------------------------- operations

    async fn select_video(
        &mut self,
        id: i64,
        start_time: Option<f64>,
        profile_id: i64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let current_id = match st.current_video_id {
            Some(vid) => Some(vid),
            None => st.cue.first().copied(),
        };
        let current = match current_id {
            Some(cid) => self.find_video(cid).await,
            None => None,
        };
        let toggled_same_video = current.as_ref().map(|v| v.id == id).unwrap_or(false);
        if toggled_same_video {
            st.playing = !st.playing;
        } else {
            st.current_video_id = Some(id);
            match self.find_video(id).await {
                Some(new_video) => {
                    if let Err(e) =
                        video_repo::add_history_for_video(&self.pool, id, profile_id).await
                    {
                        tracing::warn!("Video history add failed for video {}: {}", id, e);
                    }
                    let resume = match start_time {
                        Some(t) => t,
                        None => video_repo::get_resume_time(
                            &self.pool,
                            profile_id,
                            new_video.id,
                            new_video.duration_seconds(),
                        )
                        .await
                        .unwrap_or(0.0),
                    };
                    st.current_time = resume;
                    st.preferred_audio_language = new_video.preferred_audio_language.clone();
                    st.default_audio_track_id = new_video.default_audio_track_id;
                }
                None => {
                    st.current_time = start_time.unwrap_or(0.0);
                }
            }
            st.playing = true;
            if !st.cue.contains(&id) {
                if let Some(last) = st.cue.last().copied() {
                    let _ = last;
                }
                st.cue.push(id);
            }
            st.cue_index = st
                .cue
                .iter()
                .position(|x| *x == id)
                .map(|i| i as i32)
                .unwrap_or(0);
        }
        st.last_update_time = now_ms();
        let st = self.update_state(st, true).await?;
        if toggled_same_video {
            self.send_playing_command(&st);
        }
        Ok(())
    }

    async fn toggle_play(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.playing = !st.playing;
        st.last_update_time = now_ms();
        let st = self.update_state(st, true).await?;
        self.send_playing_command(&st);
        Ok(())
    }

    async fn resume_play(&mut self, profile_id: i64) -> Result<bool, String> {
        let st = self.get_state(profile_id).await?;
        if st.current_video_id.is_some() {
            self.toggle_play(profile_id).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn pause(&mut self, profile_id: i64) -> Result<(), String> {
        let st = self.get_state(profile_id).await?;
        if st.playing {
            self.toggle_play(profile_id).await?;
        }
        Ok(())
    }

    async fn stop_playback(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        queue_clear(&mut st);
        st.collection_id = None;
        st.playing = false;
        st.last_update_time = now_ms();
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn advance_video(
        &mut self,
        forward: bool,
        _from_video_end: bool,
        profile_id: i64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if let Some(cur) = st.current_video_id
            && let Err(e) = video_repo::add_history_for_video(&self.pool, cur, profile_id).await
        {
            tracing::warn!("Video history add failed for video {}: {}", cur, e);
        }
        if st.cue.is_empty() {
            if let Some(collection_id) = st.collection_id {
                if let Err(e) =
                    video_repo::mark_collection_completed(&self.pool, profile_id, collection_id)
                        .await
                {
                    tracing::warn!(
                        "Collection {} mark completed failed for profile {}: {}",
                        collection_id,
                        profile_id,
                        e
                    );
                }
                st.collection_id = None;
            }
            return self.stop_playback(profile_id).await;
        }
        let next_video_id = queue_advance(&mut st, forward);
        let Some(next_id) = next_video_id else {
            if let Some(collection_id) = st.collection_id {
                if let Err(e) =
                    video_repo::mark_collection_completed(&self.pool, profile_id, collection_id)
                        .await
                {
                    tracing::warn!(
                        "Collection {} mark completed failed for profile {}: {}",
                        collection_id,
                        profile_id,
                        e
                    );
                }
                st.collection_id = None;
            }
            return self.stop_playback(profile_id).await;
        };
        if let Some(collection_id) = st.collection_id {
            let total_entries = st.cue.len() as i64;
            let entry_index = st.cue_index as i64;
            if let Err(e) = video_repo::update_collection_progress(
                &self.pool,
                profile_id,
                collection_id,
                Some(next_id),
                entry_index,
                total_entries,
                entry_index,
            )
            .await
            {
                tracing::warn!(
                    "Collection {} progress update failed for profile {}: {}",
                    collection_id,
                    profile_id,
                    e
                );
            }
        }
        st.current_video_id = Some(next_id);
        st.current_time = 0.0;
        st.playing = true;
        st.last_update_time = now_ms();
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn next(&mut self, profile_id: i64) -> Result<(), String> {
        self.advance_video(true, false, profile_id).await
    }

    async fn previous(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.current_time > 3.0 {
            st.current_time = 0.0;
            st.last_update_time = now_ms();
            let st = self.update_state(st, true).await?;
            self.send_seek_command(0.0, &st);
            return Ok(());
        }
        self.advance_video(false, false, profile_id).await
    }

    async fn on_client_disconnect(&mut self, profile_id: i64) -> Result<(), String> {
        // Java `onClientDisconnect` reads the existing row directly and
        // returns when there is none (it does not create or save state).
        let mut st = match video_repo::load_profile_session_state(&self.pool, profile_id).await {
            Ok(Some(st)) => st,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::warn!(
                    "onClientDisconnect: state lookup failed for profile {}: {}",
                    profile_id,
                    e
                );
                return Ok(());
            }
        };
        st.last_update_time = now_ms();
        if let Some(vid) = st.current_video_id
            && st.current_time > 0.0
        {
            let _ = video_repo::update_video_progress(&self.pool, profile_id, vid, st.current_time)
                .await;
        }
        Ok(())
    }

    async fn change_volume(&mut self, level: f64, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let level = if level.is_nan() {
            0.0
        } else {
            level.clamp(0.0, 1.0)
        };
        st.volume = level;
        st.last_update_time = now_ms();
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn set_seconds(&mut self, seconds: f64, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        st.current_time = seconds.max(0.0);
        st.last_update_time = now_ms();
        let st = self.update_state(st, true).await?;
        self.send_seek_command(st.current_time, &st);
        Ok(())
    }

    async fn report_client_state(
        &mut self,
        profile_id: i64,
        video_id: i64,
        playing: bool,
        current_time: f64,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if st.profile_id.is_none() {
            st.profile_id = Some(profile_id);
        }
        if let Some(cur) = st.current_video_id
            && cur != video_id
        {
            return Ok(()); // stale player
        }
        if playing && Self::is_report_stale(&st, current_time) {
            return Ok(());
        }
        st.current_video_id = Some(video_id);
        st.playing = playing;
        st.current_time = current_time;
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn report_progress(
        &mut self,
        profile_id: i64,
        video_id: i64,
        seconds: f64,
        playing: bool,
    ) -> Result<(), String> {
        if let Err(e) =
            video_repo::update_video_progress(&self.pool, profile_id, video_id, seconds).await
        {
            tracing::error!("Video progress update failed for video {}: {}", video_id, e);
        }
        let mut st = self.get_state(profile_id).await?;
        if st.current_video_id == Some(video_id)
            && (!playing || !Self::is_report_stale(&st, seconds))
        {
            st.current_time = seconds;
            st.playing = playing;
            self.update_state(st, true).await?;
        }
        Ok(())
    }

    async fn add_to_queue(
        &mut self,
        video_ids: Vec<i64>,
        play_next: bool,
        profile_id: i64,
    ) -> Result<(), String> {
        if video_ids.is_empty() {
            return Ok(());
        }
        let mut st = self.get_state(profile_id).await?;
        queue_add(&mut st, &video_ids, play_next);
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn remove_from_queue(&mut self, video_id: i64, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        queue_remove(&mut st, video_id);
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn clear_queue(&mut self, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        queue_clear(&mut st);
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn play_collection(
        &mut self,
        profile_id: i64,
        collection_id: i64,
        video_ids: Vec<i64>,
        start_index: usize,
    ) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        // clear + populateCue(videoIds)
        st.cue = video_ids;
        st.original_cue.clear();
        st.cue_index = if st.cue.is_empty() { -1 } else { 0 };
        st.current_video_id = st.cue.first().copied();
        st.playing = !st.cue.is_empty();
        st.current_time = 0.0;
        // playCollection overrides
        st.cue_index = start_index as i32;
        if let Some(vid) = st.cue.get(start_index).copied() {
            st.current_video_id = Some(vid);
        }
        st.current_time = 0.0;
        st.playing = true;
        st.collection_id = Some(collection_id);
        // selectVideo(videoId, 0.0): record history and refresh audio preferences.
        if let Some(vid) = st.current_video_id
            && let Some(video) = self.find_video(vid).await
        {
            if let Err(e) = video_repo::add_history_for_video(&self.pool, vid, profile_id).await {
                tracing::warn!("Video history add failed for video {}: {}", vid, e);
            }
            st.preferred_audio_language = video.preferred_audio_language.clone();
            st.default_audio_track_id = video.default_audio_track_id;
        }
        st.last_update_time = now_ms();
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn move_in_queue(&mut self, from: i32, to: i32, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        let len = st.cue.len() as i32;
        if from < 0 || from >= len || to < 0 || to > len {
            return Ok(());
        }
        let video_id = st.cue.remove(from as usize);
        st.cue.insert(to as usize, video_id);
        let current_index = st.cue_index;
        if current_index == from {
            st.cue_index = to;
        } else if from < current_index && to >= current_index {
            st.cue_index = current_index - 1;
        } else if from > current_index && to <= current_index {
            st.cue_index = current_index + 1;
        }
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn skip_to_queue_index(&mut self, index: i32, profile_id: i64) -> Result<(), String> {
        let mut st = self.get_state(profile_id).await?;
        if index < 0 || index as usize >= st.cue.len() {
            return Ok(());
        }
        if let Some(cur) = st.current_video_id {
            let _ = video_repo::add_history_for_video(&self.pool, cur, profile_id).await;
        }
        st.cue_index = index;
        st.current_video_id = Some(st.cue[index as usize]);
        st.current_time = 0.0;
        st.playing = true;
        if let Some(cur) = st.current_video_id {
            let _ = video_repo::add_history_for_video(&self.pool, cur, profile_id).await;
        }
        self.update_state(st, true).await?;
        Ok(())
    }

    async fn get_queue_page(
        &mut self,
        page: i64,
        limit: i64,
        profile_id: i64,
    ) -> Result<Value, String> {
        let st = self.get_state(profile_id).await?;
        let total = st.cue.len() as i64;
        let limit = limit.max(1);
        let from = ((page.max(1) - 1) * limit) as usize;
        if from >= st.cue.len() {
            return Ok(json!({ "videos": [], "totalSize": total }));
        }
        let to = (from + limit as usize).min(st.cue.len());
        let page_ids = &st.cue[from..to];
        let videos = video_repo::find_videos_by_ids(&self.pool, page_ids)
            .await
            .map_err(|e| {
                tracing::error!("Video queue page load failed: {}", e);
                "Failed to load queue".to_string()
            })?;
        Ok(json!({
            "videos": videos.iter().map(|v| v.to_json()).collect::<Vec<_>>(),
            "totalSize": total,
        }))
    }
}

// ---------------------------------------------------------------- queue helpers

fn queue_clear(st: &mut ProfileSessionState) {
    st.cue.clear();
    st.original_cue.clear();
    st.cue_index = -1;
    st.current_video_id = None;
    st.playing = false;
    st.current_time = 0.0;
}

fn queue_add(st: &mut ProfileSessionState, video_ids: &[i64], play_next: bool) {
    if video_ids.is_empty() {
        return;
    }
    let mut insert_index = if play_next && st.cue_index >= 0 {
        (st.cue_index + 1) as usize
    } else {
        st.cue.len()
    };
    for id in video_ids {
        if !st.cue.contains(id) {
            if insert_index > st.cue.len() {
                insert_index = st.cue.len();
            }
            st.cue.insert(insert_index, *id);
            insert_index += 1;
        }
    }
}

fn queue_remove(st: &mut ProfileSessionState, video_id: i64) {
    let Some(index) = st.cue.iter().position(|x| *x == video_id) else {
        return;
    };
    st.cue.remove(index);
    if st.current_video_id == Some(video_id) {
        if st.cue.is_empty() {
            st.current_video_id = None;
            st.playing = false;
            st.cue_index = -1;
        } else {
            let next_index = index.min(st.cue.len() - 1);
            st.cue_index = next_index as i32;
            st.current_video_id = Some(st.cue[next_index]);
            st.current_time = 0.0;
        }
    } else if index < st.cue_index.max(0) as usize {
        st.cue_index -= 1;
    }
}

fn queue_advance(st: &mut ProfileSessionState, forward: bool) -> Option<i64> {
    if st.cue.is_empty() {
        return None;
    }
    if !forward {
        let prev_index = (st.cue_index - 1).max(0);
        st.cue_index = prev_index;
        return st.cue.get(prev_index as usize).copied();
    }
    let next_index = st.cue_index + 1;
    if next_index < 0 || next_index as usize >= st.cue.len() {
        st.playing = false;
        return None;
    }
    st.cue_index = next_index;
    st.cue.get(next_index as usize).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_cue() -> ProfileSessionState {
        let mut st = ProfileSessionState {
            profile_id: Some(1),
            cue: vec![10, 20, 30],
            ..ProfileSessionState::default()
        };
        st.cue_index = 0;
        st.current_video_id = Some(10);
        st
    }

    #[test]
    fn queue_add_play_next_inserts_after_current() {
        let mut st = state_with_cue();
        queue_add(&mut st, &[99, 10], true);
        assert_eq!(st.cue, vec![10, 99, 20, 30]);
    }

    #[test]
    fn queue_advance_and_clear() {
        let mut st = state_with_cue();
        assert_eq!(queue_advance(&mut st, true), Some(20));
        assert_eq!(queue_advance(&mut st, true), Some(30));
        assert_eq!(queue_advance(&mut st, true), None);
        assert!(!st.playing);
        queue_clear(&mut st);
        assert!(st.cue.is_empty());
        assert_eq!(st.cue_index, -1);
        assert!(st.current_video_id.is_none());
    }

    #[test]
    fn queue_remove_current_moves_to_next() {
        let mut st = state_with_cue();
        queue_remove(&mut st, 10);
        assert_eq!(st.cue, vec![20, 30]);
        assert_eq!(st.current_video_id, Some(20));
        assert_eq!(st.cue_index, 0);
    }
}
