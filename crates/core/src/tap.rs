//! Lets a recorder listen to a room from inside the process, without a network hop.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Instant;

use meetkit_protocol::{Layout, ParticipantInfo, RecordingInfo, RecordingOptions, Stage, TrackInfo};

use crate::forward::Codec;
use crate::node::RoomRef;

/// Media waiting for a recorder before new packets are dropped. A recorder this far behind can't
/// keep up, and the memory is better spent on the call.
const MAX_QUEUED: usize = 20_000;

/// Implemented by the recorder and given to [`crate::NodeConfig`]. Methods are called on the
/// media thread, so they must return quickly.
pub trait Recorder: Send + Sync {
    fn start(&self, tap: Tap, options: RecordingOptions) -> Result<RecordingInfo, String>;
    /// Stop recording. Progress is reported through [`RoomControl::recording_changed`].
    fn stop(&self, id: &str) -> Result<(), String>;
    fn pause(&self, id: &str, paused: bool) -> Result<(), String>;
    fn set_layout(&self, id: &str, layout: Layout) -> Result<(), String>;
}

pub enum TapEvent {
    ParticipantJoined(ParticipantInfo),
    ParticipantUpdated(ParticipantInfo),
    ParticipantLeft {
        identity: String,
    },
    TrackPublished {
        identity: String,
        key: u32,
        info: TrackInfo,
    },
    TrackUnpublished {
        key: u32,
    },
    TrackMuted {
        key: u32,
        muted: bool,
    },
    Media(TapPacket),
    /// Who is talking, loudest first, with levels from 0 to 1.
    Speakers(Vec<(String, f32)>),
    Spotlight(Option<String>),
    Stage(Stage),
    /// The room closed. Finish the file.
    Closed,
}

#[derive(Clone)]
pub struct TapPacket {
    pub track: u32,
    pub codec: Codec,
    /// Changes when the server switches simulcast layers, always on a keyframe.
    pub layer: u8,
    pub seq: u64,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: Arc<[u8]>,
    /// When this was captured, on this machine's clock. Comparable across tracks.
    pub captured: Instant,
}

/// A recorder's end of the connection to a room.
pub struct Tap {
    pub room: String,
    pub recording_id: String,
    /// Where this recording's events go, if the recording or its room names an address.
    pub webhook_url: Option<String>,
    pub events: TapReceiver,
    pub control: RoomControl,
}

pub struct TapReceiver {
    rx: mpsc::Receiver<TapEvent>,
    queued: Arc<AtomicUsize>,
}

impl TapReceiver {
    pub fn recv_deadline(&self, deadline: Instant) -> Result<TapEvent, mpsc::RecvTimeoutError> {
        let wait = deadline.saturating_duration_since(Instant::now());
        let e = self.rx.recv_timeout(wait)?;
        self.queued.fetch_sub(1, Relaxed);
        Ok(e)
    }
}

pub(crate) struct TapSender {
    tx: mpsc::Sender<TapEvent>,
    queued: Arc<AtomicUsize>,
}

pub(crate) fn channel() -> (TapSender, TapReceiver) {
    let (tx, rx) = mpsc::channel();
    let queued = Arc::new(AtomicUsize::new(0));
    (TapSender { tx, queued: queued.clone() }, TapReceiver { rx, queued })
}

impl TapSender {
    /// False once the recorder has gone away.
    pub fn send(&self, e: TapEvent) -> bool {
        if matches!(e, TapEvent::Media(_)) && self.queued.load(Relaxed) > MAX_QUEUED {
            return true;
        }
        self.queued.fetch_add(1, Relaxed);
        self.tx.send(e).is_ok()
    }
}

/// What one track of a recording needs from the room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TapDemand {
    pub track: u32,
    /// Size it will be drawn at. `None` means don't send it.
    pub size: Option<(u32, u32)>,
}

/// Lets the recorder talk back to its room.
#[derive(Clone)]
pub struct RoomControl {
    pub(crate) room: RoomRef,
    pub(crate) recording_id: String,
}

impl RoomControl {
    /// Replaces the previous demands.
    pub fn set_demands(&self, demands: Vec<TapDemand>) {
        self.room.tap(self.recording_id.clone(), TapCommand::Demands(demands));
    }
    pub fn request_keyframe(&self, track: u32) {
        self.room.tap(self.recording_id.clone(), TapCommand::Keyframe(track));
    }
    /// Tells participants and webhooks. Once nothing is being recorded any more, this also
    /// disconnects the tap.
    pub fn recording_changed(&self, info: RecordingInfo) {
        self.room.tap(self.recording_id.clone(), TapCommand::Changed(Box::new(info)));
    }
}

pub(crate) enum TapCommand {
    Demands(Vec<TapDemand>),
    Keyframe(u32),
    Changed(Box<RecordingInfo>),
}
