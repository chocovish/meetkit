//! Remembers finished recordings, and finishes those that a crash interrupted.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use meetkit_protocol::{RecordingInfo, RoomInfo, WebhookEvent, WebhookKind, now_ms};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::App;

/// Enough to answer questions about recent recordings. The webhook is the lasting record.
const REMEMBERED: usize = 1_000;
const RECOVERY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Finished(Mutex<VecDeque<RecordingInfo>>);

impl Finished {
    fn add(&self, r: RecordingInfo) {
        let mut all = self.0.lock();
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
    let finished = app.finished.0.lock().iter().find(|r| r.id == id).cloned();
    let rendering = || app.recorder.as_ref()?.rendering(id);
    if let Some(r) = finished.or_else(rendering) {
        return Some(r);
    }
    for room in app.node.rooms().await {
        let Ok(room) = app.node.room(&room.name) else { continue };
        let all = room.recordings().await.unwrap_or_default();
        if let Some(r) = all.into_iter().find(|r| r.id == id) {
            return Some(r);
        }
    }
    None
}

/// Passes events on to webhooks.
pub async fn watch(app: Arc<App>, mut events: mpsc::UnboundedReceiver<WebhookEvent>) {
    while let Some(e) = events.recv().await {
        if let (WebhookKind::RecordingEnded, Some(r)) = (e.event, &e.recording) {
            app.finished.add(r.clone());
        }
        app.webhooks.send(Arc::new(e));
    }
}

/// Announce a recording that no room announces.
pub fn report(app: &App, r: RecordingInfo, webhook_url: Option<String>) {
    app.finished.add(r.clone());
    app.webhooks.send(Arc::new(WebhookEvent {
        id: meetkit_core::new_id("EV"),
        event: WebhookKind::RecordingEnded,
        created_at: now_ms(),
        room: RoomInfo::gone(&r.room),
        participant: None,
        track: None,
        recording: Some(r),
        webhook_url,
    }));
}

pub async fn recover(app: Arc<App>) {
    let Some(recorder) = &app.recorder else { return };
    loop {
        for r in recorder.recover().await {
            report(&app, r, None);
        }
        tokio::time::sleep(RECOVERY_INTERVAL).await;
    }
}
