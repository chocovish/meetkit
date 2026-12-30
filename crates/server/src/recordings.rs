//! Remembers recordings that have ended, and finishes those that a crash interrupted.

use std::collections::VecDeque;
use std::sync::Arc;

use meetkit_protocol::{
    RecordingInfo, RecordingMode, RoomInfo, ServerStatus, WebhookEvent, WebhookKind, now_ms,
};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::App;

/// Enough to answer questions about recent recordings. The webhook is the lasting record.
const REMEMBERED: usize = 1_000;

#[derive(Default)]
pub struct Known(Mutex<VecDeque<RecordingInfo>>);

impl Known {
    pub fn put(&self, r: RecordingInfo) {
        let mut all = self.0.lock();
        // News from other servers can arrive late.
        if !r.status.is_finished() && all.iter().any(|x| x.id == r.id && x.status.is_finished()) {
            return;
        }
        all.retain(|x| x.id != r.id);
        all.push_back(r);
        if all.len() > REMEMBERED {
            all.pop_front();
        }
    }

    pub fn of_room(&self, room: &str) -> Vec<RecordingInfo> {
        self.0.lock().iter().filter(|r| r.room == room).cloned().collect()
    }
}

pub async fn find(app: &App, id: &str) -> Option<RecordingInfo> {
    let known = app.known.0.lock().iter().find(|r| r.id == id).cloned();
    if let Some(r) = known {
        return Some(match &app.composer {
            Some(c) => c.refresh(r).await,
            None => r,
        });
    }
    for room in app.node.rooms().await {
        let Ok(room) = app.node.room(&room.name) else { continue };
        let all = room.recordings().await.unwrap_or_default();
        if let Some(r) = all.into_iter().find(|r| r.id == id) {
            return Some(r);
        }
    }
    // It may have been made on another server.
    app.composer.as_ref()?.ask(id).await
}

/// Those that have ended, and those of the room as it is now.
pub async fn of_room(app: &App, name: &str) -> Vec<RecordingInfo> {
    let mut all = vec![];
    for r in app.known.of_room(name) {
        all.push(match &app.composer {
            Some(c) => c.refresh(r).await,
            None => r,
        });
    }
    if let Ok(room) = app.node.room(name) {
        // The room may be gone by the time it is asked.
        let current = room.recordings().await.unwrap_or_default();
        // It doesn't hear what happens to a recording once that has ended.
        let news: Vec<_> = current.into_iter().filter(|c| all.iter().all(|r| r.id != c.id)).collect();
        all.extend(news);
    }
    all
}

/// The raw file of a recording, given its id or that file's path. An id that nobody knows here is
/// returned as it is. Fails while the recording is running or its own video is being made, since
/// the raw file may be deleted after that.
pub async fn source(app: &App, id_or_path: &str) -> Result<String, String> {
    if let Some(c) = &app.composer {
        let (queued, composing, _) = c.jobs().await;
        let is = |r: &RecordingInfo| {
            r.id == id_or_path || r.raw_file.as_ref().is_some_and(|f| f.path == id_or_path)
        };
        if queued.iter().chain(&composing).any(is) {
            return Err("this recording's video is already being made. Wait for recording_ended".into());
        }
    }
    if !id_or_path.starts_with("RE_") {
        return Ok(id_or_path.into());
    }
    match find(app, id_or_path).await {
        Some(r) if !r.status.is_over() => Err("this recording is still running. Stop it first".into()),
        Some(r) => {
            // With mode raw, the recording itself is the raw file.
            let own = r.files.into_iter().find(|_| r.mode == RecordingMode::Raw);
            Ok(r.raw_file.or(own).map_or_else(|| id_or_path.into(), |f| f.path))
        }
        None => Ok(id_or_path.into()),
    }
}

/// What this server is doing, and what is waiting.
pub async fn status(app: &App) -> ServerStatus {
    let mut calls = app.node.rooms().await;
    let mut recording = vec![];
    for room in &calls {
        let Ok(room) = app.node.room(&room.name) else { continue };
        let all = room.recordings().await.unwrap_or_default();
        recording.extend(all.into_iter().filter(|r| !r.status.is_over()));
    }
    calls.retain(|r| r.participant_count + r.attendee_count > 0);
    let (queued, composing, redis_connected) = match &app.composer {
        Some(c) => c.jobs().await,
        None => Default::default(),
    };
    let compose_limit = app.composer.as_ref().map_or(0, |c| c.limit()) as u32;
    let role = app.config.role;
    ServerStatus { role, calls, recording, queued, composing, compose_limit, redis_connected }
}

/// Passes events on to webhooks.
pub async fn watch(app: Arc<App>, mut events: mpsc::UnboundedReceiver<WebhookEvent>) {
    while let Some(e) = events.recv().await {
        let mut job = None;
        if let Some(r) = &e.recording {
            match e.event {
                WebhookKind::RecordingEnded => app.known.put(r.clone()),
                WebhookKind::RecordingQueued => {
                    app.known.put(r.clone());
                    job = app.recorder.as_ref().and_then(|x| x.take_job(r));
                }
                _ => {}
            }
            if let Some(job) = &mut job {
                job.room = Some(e.room.clone());
            }
        }
        // First the news that it waits, then what becomes of it.
        app.webhooks.send(Arc::new(e));
        if let (Some(composer), Some(job)) = (&app.composer, job) {
            composer.add(job);
        }
    }
}

/// Take care of what a process left behind that is gone. Runs until it is aborted.
pub async fn recover(app: Arc<App>) {
    let (Some(recorder), Some(composer)) = (&app.recorder, &app.composer) else { return };
    loop {
        let found = recorder.recover().await;
        for r in found.ended {
            app.known.put(r.clone());
            app.webhooks.send(Arc::new(WebhookEvent {
                id: meetkit_core::new_id("EV"),
                event: WebhookKind::RecordingEnded,
                created_at: now_ms(),
                room: RoomInfo::gone(&r.room),
                participant: None,
                track: None,
                recording: Some(r),
                webhook_url: None,
            }));
        }
        found.jobs.into_iter().for_each(|job| composer.add(job));
        tokio::time::sleep(recorder.recovery_interval()).await;
    }
}
