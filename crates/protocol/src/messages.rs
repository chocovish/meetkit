//! WebSocket messages. JSON, one message per frame.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ts_rs::TS;

use crate::recording::{Layout, RecordingInfo, RecordingOptions};
use crate::room::*;

/// A client message. Set `id` to get an `ack` with the result.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(optional_fields)]
pub struct ClientEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    #[serde(flatten)]
    pub message: ClientMessage,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(optional_fields)]
#[allow(clippy::large_enum_variant)] // rare and short-lived
pub enum ClientMessage {
    /// Must be the first message. The token travels here so it never appears in a URL or log.
    Join {
        token: String,
        protocol: u32,
        /// From an earlier `joined`, to continue that session after a dropped WebSocket.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<String>,
        #[serde(default)]
        #[ts(as = "Option<AutoSubscribe>")]
        auto_subscribe: AutoSubscribe,
        #[serde(default)]
        #[ts(as = "Option<Delivery>")]
        delivery: Delivery,
    },
    /// Change how you watch. Only for those who can't publish.
    SetDelivery {
        delivery: Delivery,
    },
    /// New SDP offer for the publishing connection. `tracks` lists what this offer adds.
    Publish {
        sdp: String,
        tracks: Vec<PublishTrack>,
        /// The offer comes from a new connection that replaces the old one and its tracks.
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        fresh: bool,
    },
    Unpublish {
        sid: String,
    },
    SetMuted {
        sid: String,
        muted: bool,
    },
    /// Answer to `subscriberOffer`.
    Answer {
        offer_id: u32,
        sdp: String,
    },
    /// Repair the subscriber connection after a network change. The server answers with a
    /// `subscriberOffer`.
    RestartIce {
        /// Start over with a new connection, because the old one is gone.
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        fresh: bool,
    },
    Candidate {
        target: PeerTarget,
        candidate: String,
    },
    /// What each video element needs right now.
    Subscriptions {
        tracks: Vec<TrackDemand>,
    },
    SendData {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        /// Base64.
        payload: String,
        /// Identities to deliver to. Empty means everyone.
        #[serde(default)]
        #[ts(as = "Option<Vec<String>>")]
        to: Vec<String>,
    },
    Chat {
        text: String,
        /// Identity for a private message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<String>,
    },
    React {
        emoji: String,
    },
    RaiseHand {
        raised: bool,
    },
    AskQuestion {
        text: String,
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        anonymous: bool,
    },
    UpvoteQuestion {
        question_id: String,
        upvoted: bool,
    },
    VotePoll {
        poll_id: String,
        choices: Vec<u32>,
    },
    UpdateSelf {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attributes: Option<BTreeMap<String, String>>,
    },
    /// Needs moderation rights. The HTTP API accepts the same actions.
    Moderate {
        action: ModerationAction,
    },
    Ping {
        t: f64,
    },
    Leave,
}

/// Which tracks arrive without asking for each one in `subscriptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum AutoSubscribe {
    #[default]
    All,
    Audio,
    None,
}

/// How a viewer gets sound and pictures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    /// Directly, well under a second behind.
    #[default]
    Webrtc,
    /// As the stream at `RoomInfo.hlsUrl`, some seconds behind. Works on any network and with any
    /// number of viewers.
    Hls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum PeerTarget {
    Publisher,
    Subscriber,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct PublishTrack {
    /// `mid` of the transceiver in the offer.
    pub mid: String,
    pub source: TrackSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    #[ts(as = "Option<bool>")]
    pub muted: bool,
    /// Smallest first.
    #[serde(default)]
    #[ts(as = "Option<Vec<Layer>>")]
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct TrackDemand {
    pub sid: String,
    pub subscribed: bool,
    /// Rendered size in physical pixels. 0 with `subscribed` means hidden: keep it, send nothing.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(optional_fields)]
#[allow(clippy::large_enum_variant)] // rare and short-lived
pub enum ModerationAction {
    /// Mutes one track, or every track of `source` when `sid` is unset.
    Mute {
        identity: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<TrackSource>,
    },
    /// Mutes everyone's microphone except moderators'.
    MuteAll,
    /// Asks someone to turn a device on. They decide.
    RequestUnmute {
        identity: String,
        source: TrackSource,
    },
    Remove {
        identity: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Also refuse this identity until the room ends.
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        ban: bool,
    },
    SetRole {
        identity: String,
        role: Role,
    },
    SetPermissions {
        identity: String,
        can_publish_sources: Vec<TrackSource>,
    },
    Admit {
        identity: String,
    },
    AdmitAll,
    Deny {
        identity: String,
    },
    SetLocked {
        locked: bool,
    },
    SetWaitingRoom {
        enabled: bool,
    },
    Spotlight {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<String>,
    },
    LowerHand {
        identity: String,
    },
    SetChat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slow_mode: Option<u32>,
    },
    DeleteChat {
        message_id: String,
    },
    SetMetadata {
        metadata: String,
    },
    /// `answer` is optional: leave it out when it was answered aloud.
    AnswerQuestion {
        question_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
    },
    DismissQuestion {
        question_id: String,
    },
    CreatePoll {
        question: String,
        options: Vec<String>,
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        multiple: bool,
        /// Show running totals to everyone before the poll closes.
        #[serde(default)]
        #[ts(as = "Option<bool>")]
        live_results: bool,
    },
    ClosePoll {
        poll_id: String,
    },
    /// Bring a webinar on air.
    GoLive,
    /// End the room for everyone.
    End,
    StartRecording {
        options: RecordingOptions,
    },
    StopRecording {
        recording_id: String,
    },
    PauseRecording {
        recording_id: String,
        paused: bool,
    },
    SetRecordingLayout {
        recording_id: String,
        layout: Layout,
    },
}

impl ModerationAction {
    pub fn needs_record_grant(&self) -> bool {
        matches!(
            self,
            Self::StartRecording { .. }
                | Self::StopRecording { .. }
                | Self::PauseRecording { .. }
                | Self::SetRecordingLayout { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct ChatMessage {
    pub id: String,
    pub from: String,
    pub from_name: String,
    pub text: String,
    #[ts(type = "number")]
    pub sent_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct Question {
    pub id: String,
    pub text: String,
    /// Unset when asked anonymously, unless you moderate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    #[ts(type = "number")]
    pub asked_at: u64,
    pub upvotes: u32,
    pub answered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct Poll {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
    pub multiple: bool,
    pub open: bool,
    /// Votes per option. Unset until you may see them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<u32>>,
    pub voters: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Speaker {
    pub identity: String,
    /// 0 (silent) to 1 (loudest).
    pub level: f32,
}

/// Which track an m-line of the subscriber connection carries right now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct SlotMapping {
    pub mid: String,
    pub kind: TrackKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct WaitingParticipant {
    pub identity: String,
    pub name: String,
    #[ts(type = "number")]
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum DisconnectReason {
    /// The client asked to leave.
    ClientLeft,
    /// The same identity joined from somewhere else.
    DuplicateIdentity,
    Removed,
    Banned,
    /// A moderator refused entry from the waiting room.
    Denied,
    RoomEnded,
    RoomFull,
    RoomLocked,
    /// The server is restarting. Reconnect.
    ServerShutdown,
    InvalidToken,
    UnsupportedProtocol,
    /// Media or signalling was lost for too long.
    ConnectionLost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct JoinedState {
    pub room: RoomInfo,
    pub me: ParticipantInfo,
    /// Everyone visible to you. In webinars, attendees only see the stage.
    pub participants: Vec<ParticipantInfo>,
    /// Present this in `join.resume` after a dropped WebSocket.
    pub resume_token: String,
    /// True when the media connections survived and need no rebuild.
    pub resumed: bool,
    /// `hls` when you asked for it, or when the room has no more places for direct viewers. A
    /// `subscriberOffer` later on means it is `webrtc` again.
    pub delivery: Delivery,
    pub ice_servers: Vec<IceServer>,
    pub codecs: Vec<VideoCodec>,
    /// Seconds between client pings.
    pub ping_interval: u32,
    #[ts(type = "number")]
    pub server_time: u64,
    pub chat: Vec<ChatMessage>,
    pub questions: Vec<Question>,
    pub polls: Vec<Poll>,
    pub recordings: Vec<RecordingInfo>,
    /// Only sent to moderators.
    pub waiting: Vec<WaitingParticipant>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(optional_fields)]
pub enum ServerMessage {
    Joined(Box<JoinedState>),
    /// You are in the waiting room.
    Waiting,
    Disconnected {
        reason: DisconnectReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Ack {
        id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Id of what was created: message, question, poll or recording.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created: Option<String>,
    },
    Pong {
        t: f64,
    },

    PublisherAnswer {
        sdp: String,
        tracks: Vec<PublishedTrack>,
    },
    SubscriberOffer {
        offer_id: u32,
        sdp: String,
        /// Build a new connection for this offer and drop the old one.
        fresh: bool,
    },
    Slots {
        slots: Vec<SlotMapping>,
    },
    /// Simulcast layers someone is watching. Pause the others to save upload.
    WantedLayers {
        sid: String,
        rids: Vec<String>,
    },
    /// Sent when bandwidth forces a video to stop, and again when it resumes.
    TrackPaused {
        sid: String,
        paused: bool,
    },

    ParticipantJoined {
        participant: ParticipantInfo,
    },
    ParticipantUpdated {
        participant: ParticipantInfo,
    },
    ParticipantLeft {
        identity: String,
    },
    ParticipantCount {
        participants: u32,
        attendees: u32,
    },
    TrackPublished {
        identity: String,
        track: TrackInfo,
    },
    TrackUnpublished {
        identity: String,
        sid: String,
    },
    TrackMuted {
        identity: String,
        sid: String,
        muted: bool,
    },
    ActiveSpeakers {
        speakers: Vec<Speaker>,
    },
    ConnectionQuality {
        identity: String,
        quality: ConnectionQuality,
    },

    Data {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        payload: String,
    },
    Chat {
        message: ChatMessage,
    },
    ChatDeleted {
        message_id: String,
    },
    Reaction {
        from: String,
        emoji: String,
    },
    Question {
        question: Question,
    },
    QuestionRemoved {
        question_id: String,
    },
    Poll {
        poll: Poll,
    },

    RoomUpdated {
        room: RoomInfo,
    },
    WaitingRoom {
        waiting: Vec<WaitingParticipant>,
    },
    Recording {
        recording: RecordingInfo,
    },
    /// A moderator muted you. Turn the device off locally too.
    ForceMuted {
        sid: String,
        by: Option<String>,
    },
    UnmuteRequested {
        source: TrackSource,
        by: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PublishedTrack {
    pub mid: String,
    pub sid: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_with_and_without_id() {
        let e: ClientEnvelope = serde_json::from_str(r#"{"id":4,"type":"raiseHand","raised":true}"#).unwrap();
        assert_eq!(e.id, Some(4));
        assert!(matches!(e.message, ClientMessage::RaiseHand { raised: true }));
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"leave"}"#).unwrap();
        assert!(e.id.is_none() && matches!(e.message, ClientMessage::Leave));
    }

    #[test]
    fn nested_moderation_parses() {
        let e: ClientEnvelope = serde_json::from_str(
            r#"{"type":"moderate","action":{"type":"setRole","identity":"bob","role":"cohost"}}"#,
        )
        .unwrap();
        let ClientMessage::Moderate { action } = e.message else { panic!() };
        assert_eq!(action, ModerationAction::SetRole { identity: "bob".into(), role: Role::CoHost });
    }

    /// Writes the TypeScript definitions used by the SDKs.
    #[test]
    fn export_typescript() {
        use crate::{auth::*, recording::*, status::*, webhook::*};
        let mut out = String::from(
            "// Generated by `cargo test -p meetkit-protocol`. Do not edit.\n/* eslint-disable */\n",
        );
        macro_rules! export {
            ($($t:ty),* $(,)?) => {$(
                out.push('\n');
                if let Some(docs) = <$t as TS>::docs() { out.push_str(&docs); }
                out.push_str("export ");
                out.push_str(&<$t as TS>::decl());
                out.push('\n');
            )*};
        }
        export!(
            RoomKind,
            Role,
            Stage,
            TrackKind,
            TrackSource,
            VideoCodec,
            Layer,
            TrackInfo,
            Permissions,
            ConnectionQuality,
            ParticipantInfo,
            RoomConfig,
            AutoRecord,
            RoomInfo,
            Grants,
            Claims,
            Layout,
            PresenterPosition,
            CustomTile,
            TileContent,
            Fit,
            RecordingMode,
            StorageTarget,
            RecordingOptions,
            RecordingStatus,
            RecordingInfo,
            RecordingFile,
            WebhookEvent,
            WebhookKind,
            ServerRole,
            ServerStatus,
            ClientEnvelope,
            ClientMessage,
            AutoSubscribe,
            Delivery,
            PeerTarget,
            PublishTrack,
            TrackDemand,
            ModerationAction,
            ChatMessage,
            Question,
            Poll,
            Speaker,
            SlotMapping,
            IceServer,
            WaitingParticipant,
            DisconnectReason,
            JoinedState,
            ServerMessage,
            PublishedTrack,
        );
        out.push_str(&format!("\nexport const PROTOCOL_VERSION = {};\n", crate::PROTOCOL_VERSION));
        for sdk in ["client", "server"] {
            let root = env!("CARGO_MANIFEST_DIR");
            let path = format!("{root}/../../sdk/{sdk}/src/protocol.gen.ts");
            if std::fs::read_to_string(&path).ok().as_deref() != Some(&out) {
                std::fs::write(path, &out).unwrap();
            }
        }
    }
}
