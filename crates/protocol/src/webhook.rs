//! Events the server posts to your backend.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::recording::RecordingInfo;
use crate::room::{ParticipantInfo, RoomInfo, TrackInfo};

/// Signed like a token: the `Authorization` header is a JWT whose `sha256` claim is the hash of
/// the request body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct WebhookEvent {
    /// Unique per event. Retries reuse it, so use it to ignore duplicates.
    pub id: String,
    pub event: WebhookKind,
    #[ts(type = "number")]
    pub created_at: u64,
    pub room: RoomInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant: Option<ParticipantInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<TrackInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<RecordingInfo>,
    /// The address it goes to, if a request named one. Not part of what is sent.
    #[serde(skip)]
    #[ts(skip)]
    pub webhook_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WebhookKind {
    RoomStarted,
    RoomFinished,
    ParticipantJoined,
    ParticipantLeft,
    TrackPublished,
    TrackUnpublished,
    RecordingStarted,
    /// Recording is over and everything is stored. The MP4 is made next.
    RecordingQueued,
    /// The MP4 is being made. Sent at the start and then about every ten percent, with the
    /// percentage in `recording.progress`.
    RecordingComposing,
    RecordingEnded,
    WebinarLive,
    WebinarEnded,
}
