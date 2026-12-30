//! Rooms, participants, tracks and roles.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ts_rs::TS;

use crate::recording::RecordingOptions;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum RoomKind {
    #[default]
    Meeting,
    /// Only the stage (host, co-hosts and speakers) publishes. Attendees watch.
    Webinar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Watches, and can chat, react, raise a hand and ask questions.
    Attendee,
    /// Can publish camera, microphone and screen.
    Speaker,
    /// A speaker who can also moderate.
    CoHost,
    /// Full control, including ending the room for everyone.
    Host,
}

impl Role {
    pub fn default_for(kind: RoomKind) -> Self {
        match kind {
            RoomKind::Meeting => Role::Speaker,
            RoomKind::Webinar => Role::Attendee,
        }
    }
    pub fn is_stage(self) -> bool {
        self >= Role::Speaker
    }
    pub fn can_moderate(self) -> bool {
        self >= Role::CoHost
    }
}

/// Where a webinar is in its life. Meetings are always `live`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Speakers can see each other. Attendees see a holding screen.
    Backstage,
    #[default]
    Live,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Audio,
    Video,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum TrackSource {
    Camera,
    Microphone,
    ScreenShare,
    ScreenShareAudio,
}

impl TrackSource {
    pub fn kind(self) -> TrackKind {
        match self {
            TrackSource::Camera | TrackSource::ScreenShare => TrackKind::Video,
            TrackSource::Microphone | TrackSource::ScreenShareAudio => TrackKind::Audio,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Vp8,
}

/// One simulcast size of a video track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Layer {
    /// RTP stream id. Empty when the track is not simulcast.
    #[serde(default)]
    pub rid: String,
    pub width: u32,
    pub height: u32,
    /// Bits per second.
    #[serde(default)]
    pub max_bitrate: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct TrackInfo {
    pub sid: String,
    pub kind: TrackKind,
    pub source: TrackSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub muted: bool,
    /// Smallest first. Empty for audio.
    #[serde(default)]
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Permissions {
    pub can_publish: bool,
    pub can_publish_sources: Vec<TrackSource>,
    pub can_subscribe: bool,
    pub can_publish_data: bool,
    pub can_update_metadata: bool,
    pub can_moderate: bool,
    pub can_record: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionQuality {
    Excellent,
    Good,
    Poor,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct ParticipantInfo {
    pub sid: String,
    pub identity: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    pub role: Role,
    pub permissions: Permissions,
    #[ts(type = "number")]
    pub joined_at: u64,
    pub hidden: bool,
    /// When the hand went up, in milliseconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number")]
    pub hand_raised_at: Option<u64>,
    pub tracks: Vec<TrackInfo>,
}

/// Settings for a room. Every field has a default, so `{}` is a normal meeting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
#[ts(optional_fields)]
pub struct RoomConfig {
    #[ts(as = "Option<RoomKind>")]
    pub kind: RoomKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    /// Where to send this room's events, instead of the addresses in the server's settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    /// 0 means no limit.
    #[ts(as = "Option<u32>")]
    pub max_participants: u32,
    /// Seconds to keep a room nobody has joined.
    #[ts(as = "Option<u32>")]
    pub empty_timeout: u32,
    /// Seconds to keep the room after the last person leaves.
    #[ts(as = "Option<u32>")]
    pub departure_timeout: u32,
    /// Hold non-moderators until a moderator admits them.
    #[ts(as = "Option<bool>")]
    pub waiting_room: bool,
    #[ts(as = "Option<bool>")]
    pub locked: bool,
    #[ts(as = "Option<bool>")]
    pub chat_enabled: bool,
    /// Minimum seconds between chat messages for non-moderators. 0 turns it off.
    #[ts(as = "Option<u32>")]
    pub chat_slow_mode: u32,
    /// How many of the loudest speakers are forwarded to each person.
    #[ts(as = "Option<u8>")]
    pub audio_slots: u8,
    /// Accepted codecs, most preferred first.
    #[ts(as = "Option<Vec<VideoCodec>>")]
    pub codecs: Vec<VideoCodec>,
    /// Start webinars backstage instead of live. Ignored for meetings.
    #[ts(as = "Option<bool>")]
    pub start_backstage: bool,
    /// Record automatically once enough people have joined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_record: Option<AutoRecord>,
    /// Publish an HLS stream for viewers who don't need to interact. Unless it says `file: false`,
    /// the room is recorded with the same options too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hls: Option<RecordingOptions>,
    /// Attendees beyond this number watch the HLS stream instead of connecting directly. Needs
    /// `hls`. 0 means no limit.
    #[ts(as = "Option<u32>")]
    pub hls_after: u32,
}

impl Default for RoomConfig {
    fn default() -> Self {
        Self {
            kind: RoomKind::Meeting,
            metadata: None,
            webhook_url: None,
            max_participants: 0,
            empty_timeout: 300,
            departure_timeout: 20,
            waiting_room: false,
            locked: false,
            chat_enabled: true,
            chat_slow_mode: 0,
            audio_slots: 3,
            codecs: vec![VideoCodec::H264, VideoCodec::Vp8],
            start_backstage: true,
            auto_record: None,
            hls: None,
            hls_after: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct AutoRecord {
    pub options: RecordingOptions,
    /// Visible participants needed before recording starts. Defaults to 1.
    #[serde(default = "one")]
    #[ts(as = "Option<u32>")]
    pub min_participants: u32,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct RoomInfo {
    pub sid: String,
    pub name: String,
    pub kind: RoomKind,
    pub stage: Stage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    #[ts(type = "number")]
    pub created_at: u64,
    pub max_participants: u32,
    pub participant_count: u32,
    pub attendee_count: u32,
    pub locked: bool,
    pub waiting_room: bool,
    pub chat_enabled: bool,
    pub chat_slow_mode: u32,
    /// True while at least one recording is running.
    pub recording: bool,
    /// Identity a moderator has highlighted for everyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spotlight: Option<String>,
    /// Playlist path when HLS is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_url: Option<String>,
}

impl RoomInfo {
    /// For a room that no longer exists and of which only the name is known.
    pub fn gone(name: &str) -> Self {
        Self {
            sid: String::new(),
            name: name.into(),
            kind: RoomKind::Meeting,
            stage: Stage::Ended,
            metadata: None,
            created_at: 0,
            max_participants: 0,
            participant_count: 0,
            attendee_count: 0,
            locked: false,
            waiting_room: false,
            chat_enabled: false,
            chat_slow_mode: 0,
            recording: false,
            spotlight: None,
            hls_url: None,
        }
    }
}
