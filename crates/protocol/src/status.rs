//! What a server is doing right now.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::recording::RecordingInfo;
use crate::room::RoomInfo;

/// What a server is there for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ServerRole {
    /// Calls, and the videos of them.
    #[default]
    All,
    /// Calls. Other servers make the videos.
    Rtc,
    /// Only the videos of calls on other servers.
    Recorder,
}

/// Everything has an id, and the length of a list is how many there are.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct ServerStatus {
    pub role: ServerRole,
    /// Rooms on this server with someone in them.
    pub calls: Vec<RoomInfo>,
    /// Being recorded on this server. Those with an `hlsUrl` are live streams.
    pub recording: Vec<RecordingInfo>,
    /// Waiting for their video to be made, the next one first. With Redis: on all servers, and at
    /// most 1,000.
    pub queued: Vec<RecordingInfo>,
    /// Videos being made, with their `progress`. With Redis: on all servers.
    pub composing: Vec<RecordingInfo>,
    /// How many videos this server makes at a time. 0 if it makes none.
    pub compose_limit: u32,
    /// Only with Redis: whether it can be reached. If not, `queued` and `composing` lack what only
    /// other servers know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis_connected: Option<bool>,
}
