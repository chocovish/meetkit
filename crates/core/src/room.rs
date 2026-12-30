//! A room: who is in it, what they may do, and what everyone is told.
//!
//! Media forwarding for the same type is in `room/media.rs`.

mod media;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use meetkit_protocol::*;
use parking_lot::RwLock;
use str0m::Event;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::net::Packet;
use crate::node::{IceServers, JoinOptions, RoomRef, SignalOut};
use crate::peer::{Ctx, Peer};
use crate::social::{RateLimit, Social};
use crate::tap::{self, Recorder, RoomControl, Tap, TapCommand, TapEvent};
use crate::{FxHashMap, FxHashSet, new_id};

use media::{Demand, Subscriber, TapState, Track};

/// How long a closed room waits for its recordings to finish uploading.
const CLOSING_LIMIT: Duration = Duration::from_secs(300);
const MAX_TRACKS_PER_PERSON: usize = 8;
const MAX_ATTRIBUTES: usize = 64;
const MAX_METADATA: usize = 16 * 1024;
const PING_INTERVAL: u32 = 15;

pub(crate) struct RoomShared {
    pub this: RoomRef,
    pub registry: Weak<RwLock<FxHashMap<String, RoomRef>>>,
    pub ice_servers: IceServers,
    pub recorder: Option<Arc<dyn Recorder>>,
    pub events: Option<mpsc::UnboundedSender<WebhookEvent>>,
    pub grace: Duration,
    pub participants: Arc<AtomicUsize>,
    pub tracks: Arc<AtomicUsize>,
}

pub(crate) struct JoinRequest {
    pub claims: Claims,
    pub options: JoinOptions,
    pub signal: mpsc::Sender<SignalOut>,
    pub reply: oneshot::Sender<Result<(u32, u32), DisconnectReason>>,
}

type Reply<T> = oneshot::Sender<T>;

pub(crate) enum RoomMsg {
    Join(Box<JoinRequest>),
    Client { participant: u32, connection: u32, envelope: Box<ClientEnvelope> },
    SignalLost { participant: u32, connection: u32 },
    Moderate(Box<ModerationAction>, Reply<Result<Option<String>, String>>),
    SendData { topic: Option<String>, payload: String, to: Vec<String> },
    Info(Reply<RoomInfo>),
    Participants(Reply<Vec<ParticipantInfo>>),
    Recordings(Reply<Vec<RecordingInfo>>),
    Tap(String, TapCommand),
    Shutdown,
}

struct Participant {
    key: u32,
    sid: String,
    identity: String,
    name: String,
    metadata: Option<String>,
    attributes: BTreeMap<String, String>,
    role: Role,
    grants: Grants,
    permissions: Permissions,
    joined_at: u64,
    hand_raised_at: Option<u64>,

    signal: Option<mpsc::Sender<SignalOut>>,
    connection: u32,
    signal_lost_at: Option<Instant>,
    resume_token: String,
    limit: RateLimit,

    /// Participants this one has been told about.
    sees: FxHashSet<u32>,
    auto_subscribe: AutoSubscribe,
    delivery: Delivery,
    demands: FxHashMap<u32, Demand>,
    subscriber: Option<Subscriber>,
    publisher: Option<u64>,
    clock: crate::clock::SenderClock,
    tracks: Vec<u32>,
    quality: ConnectionQuality,
}

struct Waiting {
    key: u32,
    connection: u32,
    claims: Claims,
    auto_subscribe: AutoSubscribe,
    delivery: Delivery,
    signal: mpsc::Sender<SignalOut>,
    since: u64,
}

pub(crate) struct Room {
    name: String,
    sid: String,
    config: RoomConfig,
    shared: RoomShared,
    created_at: u64,
    stage: Stage,
    spotlight: Option<String>,
    hls_url: Option<String>,

    participants: FxHashMap<u32, Participant>,
    by_identity: FxHashMap<String, u32>,
    waiting: Vec<Waiting>,
    banned: FxHashSet<String>,
    social: Social,
    recordings: Vec<RecordingInfo>,
    /// By recording id, for those that named their own.
    recording_webhooks: FxHashMap<String, String>,
    next_key: u32,

    tracks: FxHashMap<u32, Track>,
    peers: FxHashMap<u64, Peer>,
    ssrcs: FxHashMap<(u64, u32), (u32, u8)>,
    taps: Vec<TapState>,
    dirty: Vec<u64>,
    scratch: Vec<Event>,
    keyframes: Vec<(u32, u8)>,
    media: media::MediaState,

    count_changed: bool,
    auto_record_done: bool,
    hls_started: bool,
    idle_since: Instant,
    ever_joined: bool,
    ending: bool,
    closing: Option<Instant>,
}

/// What a role allows, adjusted by explicit grants.
fn permissions_for(role: Role, g: &Grants) -> Permissions {
    use TrackSource::*;
    let can_publish = g.can_publish.unwrap_or(role.is_stage());
    let sources = if can_publish {
        g.can_publish_sources
            .clone()
            .unwrap_or_else(|| vec![Camera, Microphone, ScreenShare, ScreenShareAudio])
    } else {
        vec![]
    };
    Permissions {
        can_publish: can_publish && !sources.is_empty(),
        can_publish_sources: sources,
        can_subscribe: g.can_subscribe.unwrap_or(true),
        can_publish_data: g.can_publish_data.unwrap_or(role.is_stage()),
        can_update_metadata: g.can_update_metadata.unwrap_or(false),
        can_moderate: g.room_admin || role.can_moderate(),
        can_record: g.room_record,
    }
}

impl Participant {
    fn send(&mut self, m: &ServerMessage) {
        self.send_text(&encode(m));
    }

    fn send_text(&mut self, text: &Arc<str>) {
        let Some(tx) = &self.signal else { return };
        if tx.try_send(SignalOut::Text(text.clone())).is_err() {
            // Too slow to keep up, or gone. Dropping the channel closes the WebSocket, and the
            // client catches up by resuming.
            debug!(identity = self.identity, "signalling connection dropped");
            self.signal = None;
            self.signal_lost_at.get_or_insert_with(Instant::now);
        }
    }

    /// Sorts people by when they came. Several can come within one millisecond, and everyone must
    /// still see them in the same order.
    fn order(&self) -> (u64, u32) {
        (self.joined_at, self.key)
    }

    fn info(&self, tracks: &FxHashMap<u32, Track>) -> ParticipantInfo {
        ParticipantInfo {
            sid: self.sid.clone(),
            identity: self.identity.clone(),
            name: self.name.clone(),
            metadata: self.metadata.clone(),
            attributes: self.attributes.clone(),
            role: self.role,
            permissions: self.permissions.clone(),
            joined_at: self.joined_at,
            hidden: self.grants.hidden,
            hand_raised_at: self.hand_raised_at,
            tracks: self.tracks.iter().filter_map(|k| tracks.get(k)).map(Track::info).collect(),
        }
    }
}

fn encode(m: &ServerMessage) -> Arc<str> {
    serde_json::to_string(m).expect("messages serialise").into()
}

fn check_metadata(
    metadata: Option<&str>,
    attributes: Option<&BTreeMap<String, String>>,
) -> Result<(), String> {
    let size = metadata.map_or(0, str::len)
        + attributes.map_or(0, |a| a.iter().map(|(k, v)| k.len() + v.len()).sum());
    if size > MAX_METADATA || attributes.is_some_and(|a| a.len() > MAX_ATTRIBUTES) {
        return Err("metadata is too large".into());
    }
    Ok(())
}

impl Room {
    pub fn new(name: String, config: RoomConfig, shared: RoomShared) -> Self {
        let stage = match config.kind {
            RoomKind::Webinar if config.start_backstage => Stage::Backstage,
            _ => Stage::Live,
        };
        let room = Self {
            sid: new_id("RM"),
            created_at: now_ms(),
            stage,
            spotlight: None,
            hls_url: None,
            participants: Default::default(),
            by_identity: Default::default(),
            waiting: vec![],
            banned: Default::default(),
            social: Social::default(),
            recordings: vec![],
            recording_webhooks: Default::default(),
            next_key: 1,
            tracks: Default::default(),
            peers: Default::default(),
            ssrcs: Default::default(),
            taps: vec![],
            dirty: vec![],
            scratch: vec![],
            keyframes: vec![],
            media: Default::default(),
            count_changed: false,
            auto_record_done: false,
            hls_started: false,
            idle_since: Instant::now(),
            ever_joined: false,
            ending: false,
            closing: None,
            name,
            config,
            shared,
        };
        info!(room = room.name, "room created");
        room.emit(WebhookKind::RoomStarted, None, None, None);
        room
    }

    pub fn is_finished(&self) -> bool {
        self.closing.is_some_and(|t| self.taps.is_empty() || t.elapsed() > CLOSING_LIMIT)
    }

    fn info(&self) -> RoomInfo {
        let visible = self.participants.values().filter(|p| !p.grants.hidden);
        let (mut participants, mut attendees) = (0, 0);
        for p in visible {
            participants += 1;
            attendees += (p.role == Role::Attendee) as u32;
        }
        RoomInfo {
            sid: self.sid.clone(),
            name: self.name.clone(),
            kind: self.config.kind,
            stage: self.stage,
            metadata: self.config.metadata.clone(),
            created_at: self.created_at,
            max_participants: self.config.max_participants,
            participant_count: participants,
            attendee_count: attendees,
            locked: self.config.locked,
            waiting_room: self.config.waiting_room,
            chat_enabled: self.config.chat_enabled,
            chat_slow_mode: self.config.chat_slow_mode,
            // HLS delivery is not something participants need a recording notice for.
            recording: self.recordings.iter().any(|r| !r.status.is_over() && !self.is_hls_only(&r.id)),
            spotlight: self.spotlight.clone(),
            hls_url: self.hls_url.clone(),
        }
    }

    fn is_hls_only(&self, id: &str) -> bool {
        self.taps.iter().any(|t| t.id == id && t.hls_only)
    }

    fn emit(
        &self,
        event: WebhookKind,
        participant: Option<ParticipantInfo>,
        track: Option<TrackInfo>,
        recording: Option<RecordingInfo>,
    ) {
        let Some(tx) = &self.shared.events else { return };
        let own = recording.as_ref().and_then(|r| self.recording_webhooks.get(&r.id));
        let _ = tx.send(WebhookEvent {
            webhook_url: own.or(self.config.webhook_url.as_ref()).cloned(),
            id: new_id("EV"),
            event,
            created_at: now_ms(),
            room: self.info(),
            participant,
            track,
            recording,
        });
    }

    fn broadcast(&mut self, m: &ServerMessage) {
        let text = encode(m);
        for p in self.participants.values_mut() {
            p.send_text(&text);
        }
    }

    /// To everyone who has been told about `about`, and to `about` itself.
    fn broadcast_about(&mut self, about: u32, m: &ServerMessage) {
        let text = encode(m);
        for p in self.participants.values_mut() {
            if p.key == about || p.sees.contains(&about) {
                p.send_text(&text);
            }
        }
    }

    fn tell_moderators(&mut self, m: &ServerMessage) {
        let text = encode(m);
        for p in self.participants.values_mut().filter(|p| p.permissions.can_moderate) {
            p.send_text(&text);
        }
    }

    fn room_updated(&mut self) {
        let room = self.info();
        self.broadcast(&ServerMessage::RoomUpdated { room });
    }

    fn tap_event(&mut self, make: impl Fn() -> TapEvent) {
        for t in &mut self.taps {
            t.send(make());
        }
    }

    // ---------------------------------------------------------------- messages

    pub fn on_message(&mut self, ctx: &mut Ctx, m: RoomMsg) {
        match m {
            RoomMsg::Join(j) => self.on_join(ctx, *j),
            RoomMsg::Client { participant, connection, envelope } => {
                self.on_client(ctx, participant, connection, *envelope)
            }
            RoomMsg::SignalLost { participant, connection } => {
                if let Some(at) = self.waiting.iter().position(|w| w.key == participant) {
                    self.waiting.remove(at);
                    self.waiting_changed();
                } else if let Some(p) = self.participants.get_mut(&participant)
                    && p.connection == connection
                {
                    p.signal = None;
                    p.signal_lost_at.get_or_insert_with(Instant::now);
                }
            }
            RoomMsg::Moderate(action, reply) => {
                let result = self.moderate(ctx, None, *action);
                self.close_if_ending(ctx);
                let _ = reply.send(result);
            }
            RoomMsg::SendData { topic, payload, to } => self.send_data(None, topic, payload, &to),
            RoomMsg::Info(reply) => {
                let _ = reply.send(self.info());
            }
            RoomMsg::Participants(reply) => {
                let mut all: Vec<_> = self.participants.values().collect();
                all.sort_by_key(|p| p.order());
                let _ = reply.send(all.into_iter().map(|p| p.info(&self.tracks)).collect());
            }
            RoomMsg::Recordings(reply) => {
                let _ = reply.send(self.recordings.clone());
            }
            RoomMsg::Tap(id, cmd) => self.on_tap(&id, cmd),
            RoomMsg::Shutdown => self.close(ctx, DisconnectReason::ServerShutdown),
        }
        self.close_if_ending(ctx);
    }

    fn close_if_ending(&mut self, ctx: &mut Ctx) {
        if std::mem::take(&mut self.ending) {
            self.close(ctx, DisconnectReason::RoomEnded);
        }
    }

    fn on_join(&mut self, ctx: &mut Ctx, j: JoinRequest) {
        let JoinRequest { mut claims, options, signal, reply } = j;
        let JoinOptions { auto_subscribe, delivery, .. } = options;
        let refuse = |reply: Reply<_>, r| {
            let _ = reply.send(Err(r));
        };
        if self.closing.is_some() {
            // Dropping `reply` makes the node look the room up again.
            return;
        }
        let identity = claims.sub.clone();
        if identity.is_empty() || identity.len() > 256 {
            return refuse(reply, DisconnectReason::InvalidToken);
        }

        if let Some(token) = options.resume
            && let Some(&key) = self.by_identity.get(&identity)
            && self.participants[&key].resume_token == token
        {
            return self.resume(key, signal, reply);
        }
        if options.resume_only {
            return refuse(reply, DisconnectReason::InvalidToken);
        }

        let role = *claims.grants.role.get_or_insert(if claims.grants.room_admin {
            Role::CoHost
        } else {
            Role::default_for(self.config.kind)
        });
        let permissions = permissions_for(role, &claims.grants);
        let moderator = permissions.can_moderate;
        if self.banned.contains(&identity) {
            return refuse(reply, DisconnectReason::Banned);
        }
        if self.config.locked && !moderator {
            return refuse(reply, DisconnectReason::RoomLocked);
        }
        let replacing = self.by_identity.contains_key(&identity);
        let max = self.config.max_participants as usize;
        if max > 0 && !moderator && !replacing && self.participants.len() >= max {
            return refuse(reply, DisconnectReason::RoomFull);
        }
        if check_metadata(claims.metadata.as_deref(), Some(&claims.attributes)).is_err() {
            return refuse(reply, DisconnectReason::InvalidToken);
        }

        let key = self.next_key;
        self.next_key += 1;
        let _ = reply.send(Ok((key, 1)));
        let entry = Waiting { key, connection: 1, claims, auto_subscribe, delivery, signal, since: now_ms() };

        if self.config.waiting_room && !moderator && !entry.claims.grants.skip_waiting_room {
            self.waiting.retain(|w| {
                let same = w.claims.sub == identity;
                if same {
                    goodbye(&w.signal, DisconnectReason::DuplicateIdentity, None);
                }
                !same
            });
            let _ = entry.signal.try_send(SignalOut::Text(encode(&ServerMessage::Waiting)));
            self.waiting.push(entry);
            self.waiting_changed();
            return;
        }
        self.admit(ctx, entry);
    }

    fn resume(
        &mut self,
        key: u32,
        signal: mpsc::Sender<SignalOut>,
        reply: Reply<Result<(u32, u32), DisconnectReason>>,
    ) {
        let p = self.participants.get_mut(&key).expect("checked by caller");
        p.connection += 1;
        p.signal = Some(signal);
        p.signal_lost_at = None;
        let connection = p.connection;
        debug!(room = self.name, identity = p.identity, "session resumed");
        if reply.send(Ok((key, connection))).is_err() {
            return;
        }
        let state = self.joined_state(key, true);
        let p = self.participants.get_mut(&key).expect("still here");
        p.send(&ServerMessage::Joined(Box::new(state)));
        // Repeat what may have been lost while the socket was down.
        if let Some(offer) = p.subscriber.as_ref().and_then(Subscriber::pending_offer) {
            p.send(&offer);
        }
        self.send_slots(key);
    }

    fn admit(&mut self, ctx: &mut Ctx, w: Waiting) {
        let Claims { sub: identity, name, metadata, attributes, grants, .. } = w.claims;
        if let Some(&old) = self.by_identity.get(&identity) {
            self.leave(ctx, old, DisconnectReason::DuplicateIdentity, None);
        }
        let role = grants.role.unwrap_or(Role::default_for(self.config.kind));
        let permissions = permissions_for(role, &grants);
        let delivery = match w.delivery {
            _ if permissions.can_publish => Delivery::Webrtc,
            Delivery::Webrtc if role == Role::Attendee && self.is_full_for_direct_viewers() => Delivery::Hls,
            wanted => wanted,
        };
        let key = w.key;
        let p = Participant {
            key,
            sid: new_id("PA"),
            name: name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| identity.clone()),
            metadata,
            attributes,
            role,
            permissions,
            grants,
            joined_at: now_ms(),
            hand_raised_at: None,
            signal: Some(w.signal),
            connection: w.connection,
            signal_lost_at: None,
            resume_token: format!("{}{}", new_id("RT"), new_id("")),
            limit: RateLimit::new(40.0, 10.0),
            sees: Default::default(),
            auto_subscribe: w.auto_subscribe,
            delivery,
            demands: Default::default(),
            subscriber: None,
            publisher: None,
            clock: Default::default(),
            tracks: vec![],
            quality: ConnectionQuality::Excellent,
            identity: identity.clone(),
        };
        info!(room = self.name, identity, ?role, "joined");
        self.by_identity.insert(identity, key);
        self.participants.insert(key, p);
        self.shared.participants.fetch_add(1, Relaxed);
        self.ever_joined = true;
        self.count_changed = true;

        // The first message carries everyone already here, so mark them as seen first.
        let seen: FxHashSet<u32> =
            self.participants.keys().copied().filter(|t| self.can_see(key, *t)).collect();
        self.participants.get_mut(&key).expect("just added").sees = seen;
        let state = self.joined_state(key, false);
        self.participants.get_mut(&key).expect("just added").send(&ServerMessage::Joined(Box::new(state)));

        self.sync_visibility_of(key);
        if delivery == Delivery::Webrtc {
            self.start_subscriber(ctx, key);
        }

        let p = &self.participants[&key];
        if !p.grants.hidden {
            let info = p.info(&self.tracks);
            self.tap_event(|| TapEvent::ParticipantJoined(info.clone()));
            self.emit(WebhookKind::ParticipantJoined, Some(info), None, None);
        }
        self.start_automatic_recordings();
    }

    /// Whether more attendees should watch the HLS stream.
    fn is_full_for_direct_viewers(&self) -> bool {
        let limit = self.config.hls_after as usize;
        let direct =
            |p: &&Participant| p.role == Role::Attendee && p.delivery == Delivery::Webrtc && !p.grants.hidden;
        limit > 0
            && self.shared.recorder.is_some()
            && self.participants.values().filter(direct).count() >= limit
    }

    fn set_delivery(&mut self, ctx: &mut Ctx, key: u32, delivery: Delivery) -> Result<(), String> {
        let p = &self.participants[&key];
        if p.delivery == delivery {
            return Ok(());
        }
        if delivery == Delivery::Hls && p.permissions.can_publish {
            return Err("speakers can't watch over HLS".into());
        }
        if delivery == Delivery::Webrtc && p.role == Role::Attendee && self.is_full_for_direct_viewers() {
            return Err("there is no room for more direct viewers".into());
        }
        self.participants.get_mut(&key).expect("checked by caller").delivery = delivery;
        // For HLS this only closes the old connection.
        self.start_subscriber(ctx, key);
        Ok(())
    }

    fn joined_state(&self, key: u32, resumed: bool) -> JoinedState {
        let p = &self.participants[&key];
        let moderator = p.permissions.can_moderate;
        let mut others: Vec<_> = p.sees.iter().filter_map(|k| self.participants.get(k)).collect();
        others.sort_by_key(|o| o.order());
        JoinedState {
            room: self.info(),
            me: p.info(&self.tracks),
            participants: others.into_iter().map(|o| o.info(&self.tracks)).collect(),
            resume_token: p.resume_token.clone(),
            resumed,
            delivery: p.delivery,
            ice_servers: (self.shared.ice_servers)(&p.identity),
            codecs: self.config.codecs.clone(),
            ping_interval: PING_INTERVAL,
            server_time: now_ms(),
            chat: self.social.chat_for(&p.identity),
            questions: self.social.questions(moderator),
            polls: self.social.polls(moderator),
            recordings: self.recordings.iter().filter(|r| !r.status.is_over()).cloned().collect(),
            waiting: if moderator { self.waiting_list() } else { vec![] },
        }
    }

    fn on_client(&mut self, ctx: &mut Ctx, key: u32, connection: u32, e: ClientEnvelope) {
        if let Some(at) = self.waiting.iter().position(|w| w.key == key) {
            match e.message {
                ClientMessage::Leave => {
                    let w = self.waiting.remove(at);
                    goodbye(&w.signal, DisconnectReason::ClientLeft, None);
                    self.waiting_changed();
                }
                ClientMessage::Ping { t } => {
                    let pong = encode(&ServerMessage::Pong { t });
                    let _ = self.waiting[at].signal.try_send(SignalOut::Text(pong));
                }
                _ => {}
            }
            return;
        }
        let Some(p) = self.participants.get_mut(&key) else { return };
        if p.connection != connection {
            return;
        }
        match e.message {
            ClientMessage::Ping { t } => return p.send(&ServerMessage::Pong { t }),
            ClientMessage::Leave => {
                return self.leave(ctx, key, DisconnectReason::ClientLeft, None);
            }
            _ => {}
        }
        let result = self.handle(ctx, key, e.message);
        if let Err(e) = &result {
            debug!(room = self.name, participant = key, "request refused: {e}");
        }
        if let (Some(id), Some(p)) = (e.id, self.participants.get_mut(&key)) {
            let (error, created) = match result {
                Ok(created) => (None, created),
                Err(e) => (Some(e), None),
            };
            p.send(&ServerMessage::Ack { id, error, created });
        }
    }

    fn handle(&mut self, ctx: &mut Ctx, key: u32, m: ClientMessage) -> Result<Option<String>, String> {
        let now = Instant::now();
        let p = self.participants.get_mut(&key).expect("checked by caller");
        let chatty = matches!(
            m,
            ClientMessage::Chat { .. }
                | ClientMessage::React { .. }
                | ClientMessage::RaiseHand { .. }
                | ClientMessage::AskQuestion { .. }
                | ClientMessage::UpvoteQuestion { .. }
                | ClientMessage::VotePoll { .. }
                | ClientMessage::UpdateSelf { .. }
        );
        if chatty && !p.limit.allow(now) {
            return Err("slow down".into());
        }
        let (identity, name) = (p.identity.clone(), p.name.clone());
        let moderator = p.permissions.can_moderate;

        match m {
            ClientMessage::Join { .. } => return Err("already joined".into()),
            ClientMessage::Ping { .. } | ClientMessage::Leave => {}
            ClientMessage::Publish { sdp, tracks, fresh } => {
                self.on_publish(ctx, key, &sdp, tracks, fresh)?
            }
            ClientMessage::Unpublish { sid } => {
                let track = self.own_track(key, &sid)?;
                self.unpublish(track);
            }
            ClientMessage::SetMuted { sid, muted } => {
                let track = self.own_track(key, &sid)?;
                self.set_muted(track, muted);
            }
            ClientMessage::Answer { offer_id, sdp } => self.on_answer(ctx, key, offer_id, &sdp)?,
            ClientMessage::RestartIce { fresh } => self.restart_subscriber(ctx, key, fresh),
            ClientMessage::SetDelivery { delivery } => self.set_delivery(ctx, key, delivery)?,
            ClientMessage::Candidate { target, candidate } => self.on_candidate(ctx, key, target, &candidate),
            ClientMessage::Subscriptions { tracks } => self.on_subscriptions(key, tracks),
            ClientMessage::SendData { topic, payload, to } => {
                if !p.permissions.can_publish_data {
                    return Err("you may not send data".into());
                }
                if payload.len() > 64 * 1024 {
                    return Err("data messages are limited to 48 KB".into());
                }
                self.send_data(Some(key), topic, payload, &to);
            }
            ClientMessage::Chat { text, to } => {
                if !self.config.chat_enabled && !moderator {
                    return Err("chat is off".into());
                }
                if let Some(to) = &to {
                    let target = self.by_identity.get(to).ok_or("no such participant")?;
                    // Attendees can't discover each other, but they can write to the stage.
                    if !p.sees.contains(target) && !self.participants[target].sees.contains(&key) {
                        return Err("no such participant".into());
                    }
                }
                let slow = if moderator { 0 } else { self.config.chat_slow_mode };
                let message = self.social.add_chat(&identity, &name, &text, to.clone(), slow, now)?;
                let id = message.id.clone();
                let m = ServerMessage::Chat { message };
                match to.and_then(|t| self.by_identity.get(&t).copied()) {
                    None => self.broadcast(&m),
                    Some(target) => {
                        for k in FxHashSet::from_iter([key, target]) {
                            self.participants.get_mut(&k).expect("present").send(&m);
                        }
                    }
                }
                return Ok(Some(id));
            }
            ClientMessage::React { emoji } => {
                if emoji.is_empty() || emoji.chars().count() > 16 {
                    return Err("invalid reaction".into());
                }
                self.broadcast(&ServerMessage::Reaction { from: identity, emoji });
            }
            ClientMessage::RaiseHand { raised } => self.set_hand(key, raised),
            ClientMessage::AskQuestion { text, anonymous } => {
                let id = self.social.ask(&identity, &name, &text, anonymous)?;
                self.question_changed(&id);
                return Ok(Some(id));
            }
            ClientMessage::UpvoteQuestion { question_id, upvoted } => {
                self.social.upvote(&identity, &question_id, upvoted)?;
                self.question_changed(&question_id);
            }
            ClientMessage::VotePoll { poll_id, choices } => {
                self.social.vote(&identity, &poll_id, &choices)?;
                self.poll_changed(&poll_id);
            }
            ClientMessage::UpdateSelf { name, metadata, attributes } => {
                if !p.permissions.can_update_metadata {
                    return Err("you may not change your details".into());
                }
                check_metadata(metadata.as_deref(), attributes.as_ref())?;
                if let Some(n) = name {
                    let n = n.trim();
                    if n.is_empty() || n.chars().count() > 128 {
                        return Err("invalid name".into());
                    }
                    p.name = n.to_owned();
                }
                if metadata.is_some() {
                    p.metadata = metadata;
                }
                for (k, v) in attributes.into_iter().flatten() {
                    // An empty value removes the attribute.
                    if v.is_empty() {
                        p.attributes.remove(&k);
                    } else if p.attributes.len() < MAX_ATTRIBUTES {
                        p.attributes.insert(k, v);
                    }
                }
                self.participant_updated(key);
            }
            ClientMessage::Moderate { action } => return self.moderate(ctx, Some(key), action),
        }
        Ok(None)
    }

    fn own_track(&self, key: u32, sid: &str) -> Result<u32, String> {
        let p = &self.participants[&key];
        let found = p.tracks.iter().find(|t| self.tracks.get(t).is_some_and(|t| t.sid == sid));
        found.copied().ok_or("no such track".into())
    }

    fn send_data(&mut self, from: Option<u32>, topic: Option<String>, payload: String, to: &[String]) {
        let identity = from.map(|k| self.participants[&k].identity.clone());
        let text = encode(&ServerMessage::Data { from: identity, topic, payload });
        for p in self.participants.values_mut() {
            if Some(p.key) != from && (to.is_empty() || to.contains(&p.identity)) {
                p.send_text(&text);
            }
        }
    }

    fn set_hand(&mut self, key: u32, raised: bool) {
        let Some(p) = self.participants.get_mut(&key) else { return };
        if p.hand_raised_at.is_some() == raised {
            return;
        }
        p.hand_raised_at = raised.then(now_ms);
        self.participant_updated(key);
    }

    fn participant_updated(&mut self, key: u32) {
        let participant = self.participants[&key].info(&self.tracks);
        self.tap_event(|| TapEvent::ParticipantUpdated(participant.clone()));
        self.broadcast_about(key, &ServerMessage::ParticipantUpdated { participant });
    }

    /// Moderators and the audience may see different versions.
    fn question_changed(&mut self, id: &str) {
        let views = [false, true].map(|m| {
            self.social.question(id, m).map(|question| encode(&ServerMessage::Question { question }))
        });
        self.send_views(views);
    }

    fn poll_changed(&mut self, id: &str) {
        let views =
            [false, true].map(|m| self.social.poll(id, m).map(|poll| encode(&ServerMessage::Poll { poll })));
        self.send_views(views);
    }

    fn send_views(&mut self, views: [Option<Arc<str>>; 2]) {
        for p in self.participants.values_mut() {
            if let Some(text) = &views[p.permissions.can_moderate as usize] {
                p.send_text(text);
            }
        }
    }

    // ---------------------------------------------------------------- visibility

    fn can_see(&self, viewer: u32, target: u32) -> bool {
        if viewer == target {
            return false;
        }
        let (Some(v), Some(t)) = (self.participants.get(&viewer), self.participants.get(&target)) else {
            return false;
        };
        if t.grants.hidden {
            return false;
        }
        if self.config.kind == RoomKind::Meeting || v.permissions.can_moderate {
            return true;
        }
        // In a webinar the audience is only a number, and sees nothing until it goes live.
        t.role.is_stage() && (v.role.is_stage() || self.stage == Stage::Live)
    }

    fn sync_visibility_of(&mut self, target: u32) {
        let viewers: Vec<u32> = self.participants.keys().copied().collect();
        let joined = self
            .participants
            .get(&target)
            .map(|t| encode(&ServerMessage::ParticipantJoined { participant: t.info(&self.tracks) }));
        for v in viewers {
            self.sync_pair(v, target, joined.as_ref());
        }
    }

    fn sync_visibility_for(&mut self, viewer: u32) {
        let targets: Vec<u32> = self.participants.keys().copied().collect();
        for t in targets {
            self.sync_pair(viewer, t, None);
        }
    }

    fn sync_pair(&mut self, viewer: u32, target: u32, joined: Option<&Arc<str>>) {
        let should = self.can_see(viewer, target);
        let has = self.participants[&viewer].sees.contains(&target);
        if should == has {
            return;
        }
        let message = if should {
            joined.cloned().unwrap_or_else(|| {
                let participant = self.participants[&target].info(&self.tracks);
                encode(&ServerMessage::ParticipantJoined { participant })
            })
        } else {
            let identity = self.participants[&target].identity.clone();
            encode(&ServerMessage::ParticipantLeft { identity })
        };
        let tracks = self.participants[&target].tracks.clone();
        let v = self.participants.get_mut(&viewer).expect("viewer present");
        v.send_text(&message);
        if should {
            v.sees.insert(target);
        } else {
            v.sees.remove(&target);
        }
        if !should {
            for t in tracks {
                self.withdraw_track(viewer, t);
            }
        }
        self.media.refresh.insert(viewer);
    }

    // ---------------------------------------------------------------- leaving

    fn leave(&mut self, ctx: &mut Ctx, key: u32, reason: DisconnectReason, message: Option<String>) {
        let Some(p) = self.participants.get(&key) else { return };
        let (identity, hidden) = (p.identity.clone(), p.grants.hidden);
        info!(room = self.name, identity, ?reason, "left");
        if let Some(tx) = &p.signal {
            goodbye(tx, reason, message);
        }
        for t in p.tracks.clone() {
            self.unpublish(t);
        }
        let mut p = self.participants.remove(&key).expect("present");
        let info = p.info(&self.tracks);
        self.by_identity.remove(&identity);
        for id in p.publisher.take().into_iter().chain(p.subscriber.take().map(|s| s.peer)) {
            self.close_peer(ctx, id);
        }
        for t in self.tracks.values_mut() {
            t.viewers.retain(|v| v.0 != key);
        }
        self.shared.participants.fetch_sub(1, Relaxed);
        self.count_changed = true;
        self.idle_since = Instant::now();

        let left = encode(&ServerMessage::ParticipantLeft { identity: identity.clone() });
        for o in self.participants.values_mut() {
            if o.sees.remove(&key) {
                o.send_text(&left);
            }
        }
        if self.spotlight.as_ref() == Some(&identity) && self.closing.is_none() {
            self.set_spotlight(None);
        }
        if !hidden {
            self.tap_event(|| TapEvent::ParticipantLeft { identity: identity.clone() });
            self.emit(WebhookKind::ParticipantLeft, Some(info), None, None);
        }
    }

    fn close(&mut self, ctx: &mut Ctx, reason: DisconnectReason) {
        if self.closing.is_some() {
            return;
        }
        info!(room = self.name, ?reason, "room closed");
        self.closing = Some(Instant::now());
        for t in &mut self.taps {
            t.send(TapEvent::Closed);
        }
        for w in self.waiting.drain(..) {
            goodbye(&w.signal, reason, None);
        }
        for key in self.participants.keys().copied().collect::<Vec<_>>() {
            self.leave(ctx, key, reason, None);
        }
        if let Some(registry) = self.shared.registry.upgrade() {
            // The name is free again even while recordings are still being finished.
            registry.write().remove(&self.name);
        }
        self.stage = Stage::Ended;
        self.emit(WebhookKind::RoomFinished, None, None, None);
    }

    /// Timeouts that end a participant's session or the room.
    fn check_timeouts(&mut self, ctx: &mut Ctx, now: Instant) {
        if self.closing.is_some() {
            return;
        }
        let gone: Vec<u32> = self
            .participants
            .values()
            .filter(|p| p.signal_lost_at.is_some_and(|t| now.duration_since(t) > self.shared.grace))
            .map(|p| p.key)
            .collect();
        for key in gone {
            self.leave(ctx, key, DisconnectReason::ConnectionLost, None);
        }
        // Hidden participants don't keep a room open.
        if self.participants.values().all(|p| p.grants.hidden) && self.waiting.is_empty() {
            let limit =
                if self.ever_joined { self.config.departure_timeout } else { self.config.empty_timeout };
            if now.duration_since(self.idle_since) > Duration::from_secs(limit as u64) {
                self.close(ctx, DisconnectReason::RoomEnded);
            }
        } else {
            self.idle_since = now;
        }
    }

    // ---------------------------------------------------------------- waiting room

    fn waiting_list(&self) -> Vec<WaitingParticipant> {
        self.waiting
            .iter()
            .map(|w| WaitingParticipant {
                identity: w.claims.sub.clone(),
                name: w.claims.name.clone().unwrap_or_else(|| w.claims.sub.clone()),
                since: w.since,
            })
            .collect()
    }

    fn waiting_changed(&mut self) {
        let waiting = self.waiting_list();
        self.tell_moderators(&ServerMessage::WaitingRoom { waiting });
    }

    fn take_waiting(&mut self, identity: &str) -> Result<Waiting, String> {
        let at = self.waiting.iter().position(|w| w.claims.sub == identity);
        Ok(self.waiting.remove(at.ok_or("nobody with that identity is waiting")?))
    }

    // ---------------------------------------------------------------- moderation

    /// `by` is `None` for the HTTP API, which may do anything.
    fn moderate(
        &mut self,
        ctx: &mut Ctx,
        by: Option<u32>,
        action: ModerationAction,
    ) -> Result<Option<String>, String> {
        use ModerationAction as A;
        let by_role = by.map_or(Role::Host, |k| self.participants[&k].role);
        let by_name = by.map(|k| self.participants[&k].name.clone());
        if let Some(k) = by {
            let perms = &self.participants[&k].permissions;
            let ok = if action.needs_record_grant() { perms.can_record } else { perms.can_moderate };
            if !ok {
                return Err("you may not do that".into());
            }
        }
        let find = |room: &Self, identity: &str| -> Result<u32, String> {
            let key = *room.by_identity.get(identity).ok_or("no such participant")?;
            // A co-host can't act against the host.
            if room.participants[&key].role > by_role && by != Some(key) {
                return Err("you may not do that to someone with a higher role".into());
            }
            Ok(key)
        };

        match action {
            A::Mute { identity, sid, source } => {
                let key = find(self, &identity)?;
                let matching: Vec<u32> = self.participants[&key]
                    .tracks
                    .iter()
                    .copied()
                    .filter(|t| {
                        let t = &self.tracks[t];
                        sid.as_ref().is_none_or(|s| *s == t.sid)
                            && source.is_none_or(|s| s == t.source)
                            && !t.muted
                    })
                    .collect();
                for t in matching {
                    self.force_mute(t, by_name.clone());
                }
            }
            A::MuteAll => {
                let targets: Vec<u32> = self
                    .tracks
                    .values()
                    .filter(|t| {
                        t.source == TrackSource::Microphone
                            && !t.muted
                            && Some(t.owner) != by
                            && !self.participants[&t.owner].permissions.can_moderate
                    })
                    .map(|t| t.key)
                    .collect();
                for t in targets {
                    self.force_mute(t, by_name.clone());
                }
            }
            A::RequestUnmute { identity, source } => {
                let key = find(self, &identity)?;
                let p = self.participants.get_mut(&key).expect("found");
                if !p.permissions.can_publish_sources.contains(&source) {
                    return Err("that participant may not publish this".into());
                }
                p.send(&ServerMessage::UnmuteRequested { source, by: by_name });
            }
            A::Remove { identity, reason, ban } => {
                let key = find(self, &identity);
                if ban {
                    if by_role < Role::Host && key.is_err() {
                        return Err("no such participant".into());
                    }
                    self.banned.insert(identity.clone());
                }
                match (key, self.take_waiting(&identity)) {
                    (Ok(key), _) => {
                        let why = if ban { DisconnectReason::Banned } else { DisconnectReason::Removed };
                        self.leave(ctx, key, why, reason);
                    }
                    (Err(_), Ok(w)) => {
                        goodbye(&w.signal, DisconnectReason::Denied, reason);
                        self.waiting_changed();
                    }
                    (Err(_), Err(_)) if ban => {}
                    (Err(e), Err(_)) => return Err(e),
                }
            }
            A::SetRole { identity, role } => {
                let key = find(self, &identity)?;
                if role > by_role {
                    return Err("you can't give someone a higher role than your own".into());
                }
                let p = self.participants.get_mut(&key).expect("found");
                p.role = role;
                p.grants.role = Some(role);
                // The new role decides, whatever the original token said.
                p.grants.can_publish = None;
                p.grants.can_publish_sources = None;
                p.grants.room_admin = role.can_moderate();
                if role.is_stage() {
                    p.hand_raised_at = None;
                }
                self.permissions_changed(ctx, key);
            }
            A::SetPermissions { identity, can_publish_sources } => {
                let key = find(self, &identity)?;
                let p = self.participants.get_mut(&key).expect("found");
                p.grants.can_publish = Some(!can_publish_sources.is_empty());
                p.grants.can_publish_sources = Some(can_publish_sources);
                self.permissions_changed(ctx, key);
            }
            A::Admit { identity } => {
                let w = self.take_waiting(&identity)?;
                self.admit(ctx, w);
                self.waiting_changed();
            }
            A::AdmitAll => {
                for w in std::mem::take(&mut self.waiting) {
                    self.admit(ctx, w);
                }
                self.waiting_changed();
            }
            A::Deny { identity } => {
                let w = self.take_waiting(&identity)?;
                goodbye(&w.signal, DisconnectReason::Denied, None);
                self.waiting_changed();
            }
            A::SetLocked { locked } => {
                self.config.locked = locked;
                self.room_updated();
            }
            A::SetWaitingRoom { enabled } => {
                self.config.waiting_room = enabled;
                if !enabled {
                    self.moderate(ctx, None, A::AdmitAll)?;
                }
                self.room_updated();
            }
            A::Spotlight { identity } => {
                if let Some(i) = &identity
                    && !self.by_identity.contains_key(i)
                {
                    return Err("no such participant".into());
                }
                self.set_spotlight(identity);
            }
            A::LowerHand { identity } => {
                let key = *self.by_identity.get(&identity).ok_or("no such participant")?;
                self.set_hand(key, false);
            }
            A::SetChat { enabled, slow_mode } => {
                if let Some(e) = enabled {
                    self.config.chat_enabled = e;
                }
                if let Some(s) = slow_mode {
                    self.config.chat_slow_mode = s.min(3_600);
                }
                self.room_updated();
            }
            A::DeleteChat { message_id } => {
                self.social.delete_chat(&message_id)?;
                self.broadcast(&ServerMessage::ChatDeleted { message_id });
            }
            A::SetMetadata { metadata } => {
                check_metadata(Some(&metadata), None)?;
                self.config.metadata = Some(metadata);
                self.room_updated();
            }
            A::AnswerQuestion { question_id, answer } => {
                self.social.answer(&question_id, answer)?;
                self.question_changed(&question_id);
            }
            A::DismissQuestion { question_id } => {
                self.social.dismiss(&question_id)?;
                self.broadcast(&ServerMessage::QuestionRemoved { question_id });
            }
            A::CreatePoll { question, options, multiple, live_results } => {
                let id = self.social.create_poll(&question, &options, multiple, live_results)?;
                self.poll_changed(&id);
                return Ok(Some(id));
            }
            A::ClosePoll { poll_id } => {
                self.social.close_poll(&poll_id)?;
                self.poll_changed(&poll_id);
            }
            A::GoLive => {
                if self.config.kind != RoomKind::Webinar {
                    return Err("only webinars go live".into());
                }
                if self.stage != Stage::Live {
                    self.stage = Stage::Live;
                    self.tap_event(|| TapEvent::Stage(Stage::Live));
                    self.room_updated();
                    for key in self.participants.keys().copied().collect::<Vec<_>>() {
                        self.sync_visibility_for(key);
                    }
                    self.emit(WebhookKind::WebinarLive, None, None, None);
                    self.start_automatic_recordings();
                }
            }
            A::End => {
                if by_role < Role::Host {
                    return Err("only the host can end the room".into());
                }
                if self.config.kind == RoomKind::Webinar {
                    self.emit(WebhookKind::WebinarEnded, None, None, None);
                }
                // Closed once this request has been acknowledged.
                self.ending = true;
            }
            A::StartRecording { options } => {
                // A participant's browser must not choose where files and events go, or what they overwrite.
                let RecordingOptions { storage, path, raw_path, webhook_url, .. } = &options;
                let chosen = [storage.is_some(), path.is_some(), raw_path.is_some(), webhook_url.is_some()];
                if by.is_some() && chosen.contains(&true) {
                    return Err("only your backend can set the storage, paths and webhookUrl".into());
                }
                return self.start_recording(options, false).map(Some);
            }
            A::StopRecording { recording_id } => self.recorder()?.stop(&recording_id)?,
            A::PauseRecording { recording_id, paused } => self.recorder()?.pause(&recording_id, paused)?,
            A::SetRecordingLayout { recording_id, layout } => {
                RecordingOptions { layout: layout.clone(), ..Default::default() }.validate()?;
                self.recorder()?.set_layout(&recording_id, layout)?
            }
        }
        Ok(None)
    }

    fn set_spotlight(&mut self, identity: Option<String>) {
        self.spotlight = identity.clone();
        self.tap_event(|| TapEvent::Spotlight(identity.clone()));
        self.room_updated();
        self.media.refresh.extend(self.participants.keys());
    }

    fn permissions_changed(&mut self, ctx: &mut Ctx, key: u32) {
        let p = self.participants.get_mut(&key).expect("present");
        p.permissions = permissions_for(p.role, &p.grants);
        let allowed = p.permissions.can_publish_sources.clone();
        let moderator = p.permissions.can_moderate;
        let revoked: Vec<u32> =
            p.tracks.iter().copied().filter(|t| !allowed.contains(&self.tracks[t].source)).collect();
        for t in revoked {
            self.unpublish(t);
        }
        self.participant_updated(key);
        self.sync_visibility_of(key);
        self.sync_visibility_for(key);
        self.count_changed = true;
        // Nobody can talk with others while being seconds behind.
        let p = self.participants.get_mut(&key).expect("present");
        if p.delivery == Delivery::Hls && p.permissions.can_publish {
            p.delivery = Delivery::Webrtc;
            self.start_subscriber(ctx, key);
        }
        if moderator {
            let waiting = self.waiting_list();
            self.participants.get_mut(&key).expect("present").send(&ServerMessage::WaitingRoom { waiting });
        }
    }

    // ---------------------------------------------------------------- recording

    fn recorder(&self) -> Result<Arc<dyn Recorder>, String> {
        self.shared.recorder.clone().ok_or("recording is not enabled on this server".into())
    }

    fn start_recording(&mut self, options: RecordingOptions, hls_only: bool) -> Result<String, String> {
        options.validate()?;
        if self.closing.is_some() {
            return Err("the room has ended".into());
        }
        let recorder = self.recorder()?;
        let id = new_id("RE");
        let (tx, events) = tap::channel();
        let control = RoomControl { room: self.shared.this.clone(), recording_id: id.clone() };
        let mut state = TapState::new(id.clone(), tx, hls_only);

        // Bring the recorder up to date before live events follow.
        let mut people: Vec<&Participant> = self.participants.values().filter(|p| !p.grants.hidden).collect();
        people.sort_by_key(|p| p.order());
        for p in people {
            state.send(TapEvent::ParticipantJoined(p.info(&self.tracks)));
            for t in p.tracks.iter().filter_map(|t| self.tracks.get(t)) {
                state.send(TapEvent::TrackPublished {
                    identity: p.identity.clone(),
                    key: t.key,
                    info: t.info(),
                });
            }
        }
        state.send(TapEvent::Spotlight(self.spotlight.clone()));
        state.send(TapEvent::Stage(self.stage));

        let webhook_url = options.webhook_url.clone();
        let tap = Tap {
            room: self.name.clone(),
            recording_id: id.clone(),
            webhook_url: webhook_url.clone().or(self.config.webhook_url.clone()),
            events,
            control,
        };
        let info = recorder.start(tap, options)?;
        if let Some(url) = webhook_url {
            self.recording_webhooks.insert(id.clone(), url);
        }
        self.taps.push(state);
        self.recordings.push(info.clone());
        self.recording_changed(info, None);
        Ok(id)
    }

    fn start_automatic_recordings(&mut self) {
        if self.stage != Stage::Live || self.shared.recorder.is_none() {
            return;
        }
        if !self.auto_record_done
            && let Some(auto) = self.config.auto_record.clone()
        {
            let present = self.participants.values().filter(|p| !p.grants.hidden).count();
            if present >= auto.min_participants as usize {
                self.auto_record_done = true;
                if let Err(e) = self.start_recording(auto.options, false) {
                    warn!(room = self.name, "automatic recording failed to start: {e}");
                }
            }
        }
        if !self.hls_started
            && let Some(options) = self.config.hls.clone()
        {
            self.hls_started = true;
            // The stream is composed right now, a file only afterwards.
            let stream = RecordingOptions { hls: true, file: false, ..options.clone() };
            if let Err(e) = self.start_recording(stream, true) {
                warn!(room = self.name, "HLS failed to start: {e}");
            }
            let file = RecordingOptions { hls: false, ..options };
            if file.file
                && let Err(e) = self.start_recording(file, false)
            {
                warn!(room = self.name, "automatic recording failed to start: {e}");
            }
        }
    }

    fn recording_changed(&mut self, info: RecordingInfo, before: Option<RecordingStatus>) {
        let was_active = before.is_some_and(|s| s != RecordingStatus::Starting);
        self.broadcast(&ServerMessage::Recording { recording: info.clone() });
        if info.hls_url.is_some() {
            self.hls_url = if info.status.is_over() { None } else { info.hls_url.clone() };
        }
        self.room_updated();
        if info.status == RecordingStatus::Active && !was_active {
            self.emit(WebhookKind::RecordingStarted, None, None, Some(info));
        } else if info.status == RecordingStatus::Queued {
            self.emit(WebhookKind::RecordingQueued, None, None, Some(info));
        } else if info.status.is_finished() {
            self.emit(WebhookKind::RecordingEnded, None, None, Some(info));
        }
    }

    fn update_recording(&mut self, info: RecordingInfo) {
        let Some(r) = self.recordings.iter_mut().find(|r| r.id == info.id) else { return };
        if r.status.is_over() {
            return;
        }
        let before = r.status;
        *r = info.clone();
        self.recording_changed(info.clone(), Some(before));
        if info.status.is_over() {
            self.taps.retain(|t| t.id != info.id);
        }
    }

    fn fail_dead_taps(&mut self) {
        let dead: Vec<String> = self.taps.iter().filter(|t| t.dead).map(|t| t.id.clone()).collect();
        for id in dead {
            let Some(mut info) = self.recordings.iter().find(|r| r.id == id).cloned() else {
                continue;
            };
            warn!(room = self.name, recording = id, "recorder stopped unexpectedly");
            info.status = RecordingStatus::Failed;
            info.error = Some("the recorder stopped unexpectedly".into());
            info.ended_at = Some(now_ms());
            self.update_recording(info);
        }
    }

    // ---------------------------------------------------------------- periodic

    pub fn tick(&mut self, ctx: &mut Ctx, now: Instant) {
        self.media_tick(ctx, now);
        self.check_timeouts(ctx, now);
        self.fail_dead_taps();
        if std::mem::take(&mut self.count_changed) && self.config.kind == RoomKind::Webinar {
            let info = self.info();
            self.broadcast(&ServerMessage::ParticipantCount {
                participants: info.participant_count,
                attendees: info.attendee_count,
            });
        }
    }

    pub fn on_packet(&mut self, ctx: &mut Ctx, packet: Packet) {
        let mut events = std::mem::take(&mut self.scratch);
        if let Some(peer) = self.peers.get_mut(&packet.peer) {
            peer.receive(ctx, &packet, &mut events);
        }
        self.on_events(ctx, packet.peer, &mut events, packet.at);
        self.scratch = events;
    }

    pub fn on_timer(&mut self, ctx: &mut Ctx, peer: u64, entry: Instant, now: Instant) {
        let mut events = std::mem::take(&mut self.scratch);
        if let Some(p) = self.peers.get_mut(&peer)
            && p.timer_due(ctx, entry, now)
        {
            p.timeout(ctx, now, &mut events);
        }
        self.on_events(ctx, peer, &mut events, now);
        self.scratch = events;
    }
}

fn goodbye(tx: &mpsc::Sender<SignalOut>, reason: DisconnectReason, message: Option<String>) {
    let _ = tx.try_send(SignalOut::Text(encode(&ServerMessage::Disconnected { reason, message })));
    let _ = tx.try_send(SignalOut::Close);
}
