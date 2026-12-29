//! Tracks, connections and forwarding.
//!
//! Viewers get a fixed set of audio m-lines and a growing set of video m-lines ("slots"). Tracks
//! move in and out of slots without renegotiation, which keeps large rooms quiet.

use std::time::{Duration, Instant};

use meetkit_protocol::*;
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction as MediaDirection, KeyframeRequestKind, MediaKind, Mid, Rid};
use str0m::rtp::{ExtensionValues, RtpPacket, RtpWrite};
use str0m::{Candidate, Event};
use tracing::{debug, warn};

use super::{MAX_TRACKS_PER_PERSON, Participant, Room};
use crate::allocate::{Request, allocate, layer_for_size};
use crate::clock::TrackClock;
use crate::forward::{Codec, Entrance, Munger};
use crate::peer::{Ctx, Direction, INITIAL_BITRATE, Peer};
use crate::red::{self, History};
use crate::speakers::{self, Loudness};
use crate::tap::{TapCommand, TapEvent, TapPacket, TapSender};
use crate::{FxHashMap, FxHashSet, new_id};

/// More videos than this on one screen are too small to be useful.
const MAX_VIDEO_SLOTS: usize = 49;
const AUDIO_BITRATE: u64 = 40_000;
/// Browsers may answer one keyframe request with a large burst, so space them out.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// A layer without packets for this long has been stopped by the sender.
const LAYER_TIMEOUT: Duration = Duration::from_millis(1_000);
/// It has also been stopped when the other layers sent this many frames without it for this long, since
/// all are made from the same pictures.
const LAYER_SKIPPED: (u32, Duration) = (4, Duration::from_millis(300));
/// Longer than any gap between frames of a running layer.
const LAYER_PAUSE: Duration = Duration::from_millis(250);
/// How long a sender gets to start a layer we asked for.
const LAYER_START: Duration = Duration::from_millis(2_500);
/// Keep an unwatched layer running this long, in case someone wants it again.
const LAYER_LINGER: Duration = Duration::from_secs(3);
/// Room for one small video. Only real congestion makes a viewer do without it.
const VIDEO_FLOOR: u64 = 180_000;
/// Signs that a connection has more to carry than it can: lost packets and extra delay, and how
/// long to remember them. The first is reason for smaller video, the second for none at all.
const STRAINED: (f32, Duration, Duration) = (0.02, Duration::from_millis(80), Duration::from_secs(5));
const CONGESTED: (f32, Duration, Duration) = (0.08, Duration::from_millis(300), Duration::from_secs(20));
/// Looking for more bandwidth fills the connection with padding. When it gets this bad while we look, the
/// padding is probably the reason: share of lost packets, and extra delay.
const JAMMED: (f32, Duration) = (0.15, Duration::from_millis(80));
/// How long to leave it at that. Doubles each time it happens again soon.
const PROBE_REST: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(60));
/// The share of repeated packets above which a stream stops repeating. The usual 15% is quickly reached by
/// small pictures on a bad network, and then they stand still.
const RESENT_AT_MOST: Option<f32> = Some(0.5);
/// A connection that has been silent this long is given up on.
const PEER_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Demand {
    subscribed: bool,
    width: u32,
    height: u32,
}

/// A layer choice: what we want, what is possible, and what is flowing.
#[derive(Debug, Clone, Copy, Default)]
struct Pick {
    goal: Option<u8>,
    target: Option<u8>,
    current: Option<u8>,
}

impl Pick {
    fn bits(&self) -> u8 {
        [self.goal, self.target, self.current].iter().flatten().fold(0, |m, l| m | (1 << l))
    }

    /// Choose the running layer nearest the goal. Returns a layer that needs a keyframe.
    fn aim(&mut self, layers: &[LayerState], now: Instant) -> Option<u8> {
        let Some(goal) = self.goal else {
            *self = Self::default();
            return None;
        };
        let active = |i: &u8| layers.get(*i as usize).is_some_and(|l| l.is_active(now));
        let nearest = (0..=goal).rev().chain(goal + 1..layers.len() as u8).find(active);
        self.target = Some(nearest.unwrap_or(goal));
        nearest.filter(|t| self.current != Some(*t))
    }
}

pub(super) struct LayerState {
    info: Layer,
    ssrc: Option<u32>,
    clock: TrackClock,
    entrance: Entrance,
    bytes: u64,
    bitrate: f64,
    last_packet: Option<Instant>,
    /// Frames of other layers since then, and when the first one came.
    skipped: Option<(u32, Instant)>,
    wanted_since: Option<Instant>,
    keyframe_asked: Option<Instant>,
    keyframe_owed: bool,
}

impl LayerState {
    fn new(info: Layer, now: Instant) -> Self {
        Self {
            info,
            ssrc: None,
            clock: Default::default(),
            entrance: Default::default(),
            bytes: 0,
            bitrate: 0.0,
            last_packet: None,
            skipped: None,
            wanted_since: Some(now),
            keyframe_asked: None,
            keyframe_owed: false,
        }
    }

    fn is_active(&self, now: Instant) -> bool {
        let since = |t| now.saturating_duration_since(t);
        self.last_packet.is_some_and(|t| since(t) < LAYER_TIMEOUT)
            && !self.skipped.is_some_and(|(n, t)| n >= LAYER_SKIPPED.0 && since(t) >= LAYER_SKIPPED.1)
    }

    /// Whether asking for this layer makes sense. A sender short of bandwidth or CPU drops its
    /// larger layers, and waiting for those would leave the viewer with nothing better.
    fn is_usable(&self, now: Instant) -> bool {
        self.is_active(now)
            || self.wanted_since.is_none_or(|t| now.saturating_duration_since(t) < LAYER_START)
    }

    fn rate(&self) -> u64 {
        // For a layer that is off, what it took before says more than what it may take.
        if self.bitrate > 0.0 {
            return self.bitrate as u64;
        }
        if self.info.max_bitrate > 0 {
            return self.info.max_bitrate as u64;
        }
        (self.info.width as u64 * self.info.height as u64 * 2).clamp(100_000, 4_000_000)
    }
}

pub(super) struct Track {
    pub key: u32,
    pub sid: String,
    pub owner: u32,
    pub source: TrackSource,
    pub muted: bool,
    name: Option<String>,
    peer: u64,
    mid: Mid,
    layers: Vec<LayerState>,
    loudness: Loudness,
    history: History,
    /// Participant and slot index of everyone receiving this.
    pub viewers: Vec<(u32, u16)>,
    /// Layers the sender has been told to send, as bits.
    wanted: u8,
    unwanted_since: Option<Instant>,
}

impl Track {
    pub fn info(&self) -> TrackInfo {
        let video = self.source.kind() == TrackKind::Video;
        TrackInfo {
            sid: self.sid.clone(),
            kind: self.source.kind(),
            source: self.source,
            name: self.name.clone(),
            muted: self.muted,
            layers: if video { self.layers.iter().map(|l| l.info.clone()).collect() } else { vec![] },
        }
    }

    fn is_video(&self) -> bool {
        self.source.kind() == TrackKind::Video
    }

    fn sizes(&self) -> Vec<Layer> {
        self.layers.iter().map(|l| l.info.clone()).collect()
    }

    /// Expected bits per second of some of the layers. One that is off is judged by the running
    /// ones above it, since a still picture needs far less than the most it may use.
    fn rates(&self, layers: &[usize], now: Instant) -> Vec<u64> {
        let mut rates: Vec<u64> = layers.iter().map(|l| self.layers[*l].rate()).collect();
        for i in (1..rates.len()).rev() {
            if !self.layers[layers[i - 1]].is_active(now) {
                rates[i - 1] = rates[i - 1].min(rates[i]);
            }
        }
        rates
    }

    /// Largest usable layer worth sending for a tile of this size.
    fn layer_for(&self, size: (u32, u32), now: Instant) -> Option<u8> {
        let best = layer_for_size(&self.sizes(), size.0, size.1);
        let usable = |i: &usize| self.layers[*i].is_usable(now);
        let below = (0..=best).rev().find(usable);
        below.or_else(|| (best + 1..self.layers.len()).find(usable)).map(|i| i as u8)
    }
}

struct Slot {
    mid: Mid,
    track: Option<u32>,
    /// The client has accepted this m-line.
    ready: bool,
    munger: Munger,
    pick: Pick,
    /// Whether the client knows this is paused for lack of bandwidth.
    paused: bool,
}

impl Slot {
    fn new(mid: Mid, clock_rate: u32) -> Self {
        let first_seq = rand::random_range(1..30_000);
        Self {
            mid,
            track: None,
            ready: false,
            munger: Munger::new(clock_rate, first_seq),
            pick: Pick::default(),
            paused: false,
        }
    }

    fn assign(&mut self, track: Option<u32>) {
        self.track = track;
        self.pick = Pick::default();
        self.paused = false;
    }
}

struct PendingOffer {
    id: u32,
    sdp: String,
    fresh: bool,
    change: SdpPendingOffer,
}

/// The connection that carries media to one participant.
pub(super) struct Subscriber {
    pub peer: u64,
    audio: Vec<Slot>,
    video: Vec<Slot>,
    video_needed: usize,
    pending: Option<PendingOffer>,
    renegotiate: bool,
    estimate: u64,
    bwe: (u64, u64),
    strained: Option<Instant>,
    congested: Option<Instant>,
    /// Until when not to look for more bandwidth, and how long that rest is.
    rest: Option<(Instant, Duration)>,
}

impl Subscriber {
    /// Bits per second there are for video, of which `used` are being sent. Estimates follow what
    /// is sent and one bad measurement can halve them, so after a still picture or a burst of
    /// jitter they are far below what the network can do. Don't act on that without other signs.
    fn video_budget(&self, audio: u64, used: u64, now: Instant) -> u64 {
        let lately = |t: Option<Instant>, d| t.is_some_and(|t| now.duration_since(t) < d);
        let mut budget = self.estimate.saturating_sub(audio);
        if !lately(self.congested, CONGESTED.2) {
            budget = budget.max(VIDEO_FLOOR);
        }
        if !lately(self.strained, STRAINED.2) {
            budget = budget.max(used);
        }
        budget
    }

    fn note_network(&mut self, loss: f32, delay: Duration, now: Instant) {
        for (limit, seen) in [(STRAINED, &mut self.strained), (CONGESTED, &mut self.congested)] {
            if loss > limit.0 || delay > limit.1 {
                *seen = Some(now);
            }
        }
        let looking = self.bwe.0 > 0 && !self.is_resting(now);
        if looking && (loss > JAMMED.0 || delay > JAMMED.1) {
            let (first, most) = PROBE_REST;
            let hold = match self.rest {
                Some((end, hold)) if now.saturating_duration_since(end) < most => (hold * 2).min(most),
                _ => first,
            };
            self.rest = Some((now + hold, hold));
        }
    }

    fn is_resting(&self, now: Instant) -> bool {
        self.rest.is_some_and(|(end, _)| now < end)
    }

    pub fn pending_offer(&self) -> Option<ServerMessage> {
        self.pending.as_ref().map(|p| ServerMessage::SubscriberOffer {
            offer_id: p.id,
            sdp: p.sdp.clone(),
            fresh: p.fresh,
        })
    }

    fn slots(&mut self, kind: TrackKind) -> &mut Vec<Slot> {
        if kind == TrackKind::Audio { &mut self.audio } else { &mut self.video }
    }
}

/// A recording listening to this room.
pub(super) struct TapState {
    pub id: String,
    pub hls_only: bool,
    pub dead: bool,
    tx: TapSender,
    demands: FxHashMap<u32, TapWant>,
}

struct TapWant {
    size: (u32, u32),
    pick: Pick,
}

impl TapState {
    pub fn new(id: String, tx: TapSender, hls_only: bool) -> Self {
        Self { id, hls_only, dead: false, tx, demands: Default::default() }
    }
    pub fn send(&mut self, e: TapEvent) {
        self.dead |= !self.tx.send(e);
    }
}

#[derive(Default)]
pub(super) struct MediaState {
    /// Viewers whose slots must be worked out again.
    pub refresh: FxHashSet<u32>,
    /// Events raised while handling other events.
    late: Vec<(u64, Event)>,
    /// Audio tracks, loudest first.
    ranked: Vec<u32>,
    speakers: Vec<String>,
    ticks: u64,
    next_offer: u32,
}

/// What a viewer wants of a track: `None` when not subscribed, a zero size when off screen.
fn demand_of(v: &Participant, t: &Track) -> Option<(u32, u32)> {
    let direct = v.permissions.can_subscribe && v.delivery == Delivery::Webrtc;
    if !direct || !v.sees.contains(&t.owner) {
        return None;
    }
    if let Some(d) = v.demands.get(&t.key) {
        return d.subscribed.then_some((d.width, d.height));
    }
    let wanted = match v.auto_subscribe {
        AutoSubscribe::All => true,
        AutoSubscribe::Audio => !t.is_video(),
        AutoSubscribe::None => false,
    };
    let size = if t.source == TrackSource::ScreenShare { (1920, 1080) } else { (640, 360) };
    wanted.then_some(size)
}

fn is_visible(size: Option<(u32, u32)>) -> bool {
    size.is_some_and(|(w, h)| w > 0 && h > 0)
}

impl Room {
    // ---------------------------------------------------------------- publishing

    pub(super) fn on_publish(
        &mut self,
        ctx: &mut Ctx,
        key: u32,
        sdp: &str,
        tracks: Vec<PublishTrack>,
        fresh: bool,
    ) -> Result<(), String> {
        let now = Instant::now();
        let p = &self.participants[&key];
        if let Some(t) = tracks.iter().find(|t| !p.permissions.can_publish_sources.contains(&t.source)) {
            return Err(format!("you may not publish {:?}", t.source));
        }
        if fresh {
            for t in p.tracks.clone() {
                self.unpublish(t);
            }
            if let Some(old) = self.participants.get_mut(&key).and_then(|p| p.publisher.take()) {
                self.close_peer(ctx, old);
            }
        }
        let p = self.participants.get_mut(&key).expect("checked by caller");
        if p.tracks.len() + tracks.len() > MAX_TRACKS_PER_PERSON {
            return Err("too many tracks".into());
        }

        let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| format!("bad offer: {e}"))?;
        let existing = p.publisher.filter(|id| self.peers.contains_key(id));
        let id = existing.unwrap_or_else(|| {
            let peer =
                Peer::new(ctx, self.shared.this.key, key, Direction::Publisher, &self.config.codecs, now);
            let id = peer.id;
            self.peers.insert(id, peer);
            id
        });
        let peer = self.peers.get_mut(&id).expect("just made");
        let answer = match peer.rtc.sdp_api().accept_offer(offer) {
            Ok(a) => a.to_sdp_string(),
            Err(e) => {
                if existing.is_none() {
                    self.close_peer(ctx, id);
                }
                return Err(format!("offer refused: {e}"));
            }
        };
        p.publisher = Some(id);
        peer.renegotiated();
        peer.refresh_ufrag(ctx);
        self.settle(ctx, id);

        let mut published = vec![];
        let mut added = vec![];
        for t in tracks {
            let sid = new_id("TR");
            published.push(PublishedTrack { mid: t.mid.clone(), sid: sid.clone() });
            added.push(self.add_track(key, id, t, sid, now));
        }
        let p = self.participants.get_mut(&key).expect("checked by caller");
        p.send(&ServerMessage::PublisherAnswer { sdp: answer, tracks: published });
        for t in added {
            self.announce_track(t);
        }
        Ok(())
    }

    fn add_track(&mut self, owner: u32, peer: u64, t: PublishTrack, sid: String, now: Instant) -> u32 {
        let key = self.next_key;
        self.next_key += 1;
        let mut layers = t.layers;
        // Pick uses one bit per layer, and browsers never send more than three.
        layers.truncate(if t.source.kind() == TrackKind::Video { 4 } else { 0 });
        if layers.is_empty() {
            layers.push(Layer { rid: String::new(), width: 1280, height: 720, max_bitrate: 0 });
        }
        let count = layers.len();
        let track = Track {
            key,
            sid,
            owner,
            source: t.source,
            muted: t.muted,
            name: t.name,
            peer,
            mid: Mid::from(t.mid.as_str()),
            layers: layers.into_iter().map(|l| LayerState::new(l, now)).collect(),
            loudness: Loudness::new(),
            history: History::default(),
            viewers: vec![],
            wanted: (1u8 << count) - 1,
            unwanted_since: None,
        };
        self.tracks.insert(key, track);
        self.participants.get_mut(&owner).expect("owner present").tracks.push(key);
        self.shared.tracks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        key
    }

    fn announce_track(&mut self, key: u32) {
        let Some(t) = self.tracks.get(&key) else { return };
        let (owner, info) = (t.owner, t.info());
        if !t.is_video() {
            self.media.ranked.push(key);
        }
        let identity = self.participants[&owner].identity.clone();
        debug!(room = self.name, identity, source = ?info.source, "track published");
        self.tap_event(|| TapEvent::TrackPublished { identity: identity.clone(), key, info: info.clone() });
        self.broadcast_about(owner, &ServerMessage::TrackPublished { identity, track: info.clone() });
        for v in self.participants.values().filter(|v| v.sees.contains(&owner)) {
            self.media.refresh.insert(v.key);
        }
        let participant = self.participants[&owner].info(&self.tracks);
        self.emit(WebhookKind::TrackPublished, Some(participant), Some(info), None);
    }

    pub(super) fn unpublish(&mut self, key: u32) {
        let Some(t) = self.tracks.remove(&key) else { return };
        for (viewer, slot) in &t.viewers {
            if let Some(v) = self.participants.get_mut(viewer)
                && let Some(s) = &mut v.subscriber
                && let Some(slot) = s.slots(t.source.kind()).get_mut(*slot as usize)
            {
                slot.assign(None);
                self.media.refresh.insert(*viewer);
            }
        }
        for p in self.participants.values_mut() {
            p.demands.remove(&key);
        }
        for tap in &mut self.taps {
            tap.demands.remove(&key);
            tap.send(TapEvent::TrackUnpublished { key });
        }
        self.ssrcs.retain(|_, (track, _)| *track != key);
        self.media.ranked.retain(|k| *k != key);
        self.shared.tracks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);

        let Some(p) = self.participants.get_mut(&t.owner) else { return };
        p.tracks.retain(|k| *k != key);
        let identity = p.identity.clone();
        let participant = p.info(&self.tracks);
        self.broadcast_about(t.owner, &ServerMessage::TrackUnpublished { identity, sid: t.sid.clone() });
        self.emit(WebhookKind::TrackUnpublished, Some(participant), Some(t.info()), None);
    }

    pub(super) fn set_muted(&mut self, key: u32, muted: bool) {
        let now = Instant::now();
        let Some(t) = self.tracks.get_mut(&key) else { return };
        if t.muted == muted {
            return;
        }
        t.muted = muted;
        t.loudness.silence();
        for l in t.layers.iter_mut().filter(|l| l.wanted_since.is_some()) {
            l.wanted_since = Some(now);
        }
        let (owner, sid) = (t.owner, t.sid.clone());
        self.media.refresh.extend(t.viewers.iter().map(|v| v.0));
        let identity = self.participants[&owner].identity.clone();
        self.tap_event(|| TapEvent::TrackMuted { key, muted });
        self.broadcast_about(owner, &ServerMessage::TrackMuted { identity, sid, muted });
    }

    /// Stops forwarding at once, whether or not the client cooperates.
    pub(super) fn force_mute(&mut self, key: u32, by: Option<String>) {
        let Some(t) = self.tracks.get(&key) else { return };
        let (owner, sid) = (t.owner, t.sid.clone());
        self.set_muted(key, true);
        if let Some(p) = self.participants.get_mut(&owner) {
            p.send(&ServerMessage::ForceMuted { sid, by });
        }
    }

    // ---------------------------------------------------------------- subscribing

    pub(super) fn start_subscriber(&mut self, ctx: &mut Ctx, key: u32) {
        let now = Instant::now();
        self.release_slots(key);
        let p = self.participants.get_mut(&key).expect("checked by caller");
        let old = p.subscriber.take();
        if !p.permissions.can_subscribe || p.delivery == Delivery::Hls {
            if let Some(old) = old {
                self.close_peer(ctx, old.peer);
            }
            return;
        }
        let peer = Peer::new(ctx, self.shared.this.key, key, Direction::Subscriber, &self.config.codecs, now);
        p.subscriber = Some(Subscriber {
            peer: peer.id,
            audio: vec![],
            video: vec![],
            video_needed: 2,
            pending: None,
            renegotiate: false,
            estimate: INITIAL_BITRATE,
            bwe: (0, 0),
            strained: None,
            congested: None,
            rest: None,
        });
        self.peers.insert(peer.id, peer);
        if let Some(old) = old {
            self.close_peer(ctx, old.peer);
        }
        self.negotiate(ctx, key, false);
        self.media.refresh.insert(key);
    }

    /// The client lost its connection and wants to recover.
    pub(super) fn restart_subscriber(&mut self, ctx: &mut Ctx, key: u32, fresh: bool) {
        let healthy = self.participants[&key]
            .subscriber
            .as_ref()
            .is_some_and(|s| s.pending.is_none() && self.peers.get(&s.peer).is_some_and(|p| !p.dead));
        if healthy && !fresh {
            self.negotiate(ctx, key, true);
        } else {
            self.start_subscriber(ctx, key);
        }
    }

    /// Offer any missing m-lines, and new ICE credentials when `restart` is set.
    fn negotiate(&mut self, ctx: &mut Ctx, key: u32, restart: bool) {
        let p = self.participants.get_mut(&key).expect("checked by caller");
        let Some(s) = &mut p.subscriber else { return };
        if s.pending.is_some() {
            s.renegotiate = true;
            return;
        }
        s.renegotiate = false;
        let Some(peer) = self.peers.get_mut(&s.peer) else { return };
        let mut api = peer.rtc.sdp_api();
        let fresh = s.audio.is_empty() && s.video.is_empty();
        if fresh {
            for i in 0..self.config.audio_slots.clamp(1, 10) {
                let (stream, track) = (format!("a{i}"), format!("audio{i}"));
                let mid = api.add_media(
                    MediaKind::Audio,
                    MediaDirection::SendOnly,
                    Some(stream),
                    Some(track),
                    None,
                );
                s.audio.push(Slot::new(mid, 48_000));
            }
        }
        while s.video.len() < s.video_needed.min(MAX_VIDEO_SLOTS) {
            let i = s.video.len();
            let mid = api.add_media(
                MediaKind::Video,
                MediaDirection::SendOnly,
                Some(format!("v{i}")),
                Some(format!("video{i}")),
                None,
            );
            s.video.push(Slot::new(mid, 90_000));
        }
        if restart {
            api.ice_restart(true);
        }
        let Some((offer, change)) = api.apply() else { return };
        self.media.next_offer += 1;
        s.pending =
            Some(PendingOffer { id: self.media.next_offer, sdp: offer.to_sdp_string(), fresh, change });
        peer.refresh_ufrag(ctx);
        let id = s.peer;
        let offer = s.pending_offer().expect("just set");
        p.send(&offer);
        self.settle(ctx, id);
    }

    pub(super) fn on_answer(
        &mut self,
        ctx: &mut Ctx,
        key: u32,
        offer_id: u32,
        sdp: &str,
    ) -> Result<(), String> {
        let p = self.participants.get_mut(&key).expect("checked by caller");
        let Some(s) = &mut p.subscriber else { return Ok(()) };
        // Answers to an offer that has been replaced are of no use.
        let Some(pending) = s.pending.take_if(|o| o.id == offer_id) else { return Ok(()) };
        let answer = SdpAnswer::from_sdp_string(sdp).map_err(|e| format!("bad answer: {e}"));
        let peer = self.peers.get_mut(&s.peer).ok_or("the connection is gone")?;
        let accepted = answer.and_then(|a| {
            peer.rtc.sdp_api().accept_answer(pending.change, a).map_err(|e| format!("answer refused: {e}"))
        });
        if let Err(e) = accepted {
            warn!(room = self.name, identity = p.identity, "{e}");
            self.start_subscriber(ctx, key);
            return Err(e);
        }
        let mut api = peer.rtc.direct_api();
        for slot in s.audio.iter_mut().chain(&mut s.video).filter(|s| !s.ready) {
            slot.ready = true;
            if let Some(tx) = api.stream_tx_by_mid(slot.mid, None) {
                tx.set_rtx_cache(1_024, Duration::from_secs(3), RESENT_AT_MOST);
            }
        }
        peer.renegotiated();
        // An accepted restart switches to the credentials from the offer.
        peer.refresh_ufrag(ctx);
        let (id, again) = (s.peer, s.renegotiate);
        self.settle(ctx, id);
        if again {
            self.negotiate(ctx, key, false);
        }
        self.media.refresh.insert(key);
        Ok(())
    }

    pub(super) fn on_candidate(&mut self, ctx: &mut Ctx, key: u32, target: PeerTarget, candidate: &str) {
        let p = &self.participants[&key];
        let id = match target {
            PeerTarget::Publisher => p.publisher,
            PeerTarget::Subscriber => p.subscriber.as_ref().map(|s| s.peer),
        };
        // Browsers hide local addresses behind .local names, which don't parse. We learn the
        // real address when the browser contacts us.
        let Ok(c) = Candidate::from_sdp_string(candidate) else { return };
        if let Some(peer) = id.and_then(|id| self.peers.get_mut(&id)) {
            peer.rtc.add_remote_candidate(c);
            let id = peer.id;
            self.settle(ctx, id);
        }
    }

    pub(super) fn on_subscriptions(&mut self, key: u32, demands: Vec<TrackDemand>) {
        let p = self.participants.get_mut(&key).expect("checked by caller");
        for d in demands {
            let Some(t) = self.tracks.values().find(|t| t.sid == d.sid) else { continue };
            let demand =
                Demand { subscribed: d.subscribed, width: d.width.min(7_680), height: d.height.min(7_680) };
            p.demands.insert(t.key, demand);
        }
        self.media.refresh.insert(key);
    }

    pub(super) fn withdraw_track(&mut self, viewer: u32, track: u32) {
        let Some(t) = self.tracks.get_mut(&track) else { return };
        let kind = t.source.kind();
        let Some(at) = t.viewers.iter().position(|v| v.0 == viewer) else { return };
        let (_, slot) = t.viewers.swap_remove(at);
        if let Some(s) = self.participants.get_mut(&viewer).and_then(|v| v.subscriber.as_mut())
            && let Some(slot) = s.slots(kind).get_mut(slot as usize)
        {
            slot.assign(None);
        }
    }

    fn release_slots(&mut self, viewer: u32) {
        for t in self.tracks.values_mut() {
            t.viewers.retain(|v| v.0 != viewer);
        }
    }

    fn put_in_slot(&mut self, viewer: u32, kind: TrackKind, index: usize, track: u32) {
        let s = self.participants.get_mut(&viewer).and_then(|v| v.subscriber.as_mut());
        let slot = &mut s.expect("checked by caller").slots(kind)[index];
        if let Some(old) = slot.track.and_then(|k| self.tracks.get_mut(&k)) {
            old.viewers.retain(|v| v.0 != viewer);
        }
        slot.assign(Some(track));
        if kind == TrackKind::Audio {
            slot.pick.goal = Some(0);
            slot.pick.target = Some(0);
        }
        if let Some(t) = self.tracks.get_mut(&track) {
            t.viewers.push((viewer, index as u16));
        }
    }

    /// Bring a viewer's slots in line with what they may see and want to see.
    fn refresh(&mut self, ctx: &mut Ctx, viewer: u32, now: Instant) {
        let Some(v) = self.participants.get(&viewer) else { return };
        let Some(s) = &v.subscriber else { return };

        let assigned: Vec<u32> = s.audio.iter().chain(&s.video).filter_map(|s| s.track).collect();
        let gone: Vec<u32> = assigned
            .into_iter()
            .filter(|k| self.tracks.get(k).is_none_or(|t| demand_of(v, t).is_none()))
            .collect();
        for k in gone {
            self.withdraw_track(viewer, k);
        }

        let v = &self.participants[&viewer];
        let s = v.subscriber.as_ref().expect("checked above");
        let held: FxHashSet<u32> = s.video.iter().filter_map(|s| s.track).collect();
        let mut wanted: Vec<(u32, bool)> = self
            .tracks
            .values()
            .filter(|t| t.is_video() && is_visible(demand_of(v, t)))
            .map(|t| (t.key, held.contains(&t.key)))
            .collect();
        wanted.sort_unstable();
        // Off-screen videos keep their slot until someone else needs it, so scrolling back is
        // instant.
        let on_screen: FxHashSet<u32> = wanted.iter().map(|w| w.0).collect();
        let mut free: Vec<usize> = (0..s.video.len())
            .filter(|i| s.video[*i].track.is_none_or(|k| !on_screen.contains(&k)))
            .collect();
        // Prefer empty slots over taking one from an off-screen video.
        free.sort_by_key(|i| std::cmp::Reverse(s.video[*i].track.is_none()));
        let mut free = free.into_iter();
        for (track, _) in wanted.iter().filter(|w| !w.1) {
            let Some(index) = free.next() else { break };
            self.put_in_slot(viewer, TrackKind::Video, index, *track);
        }

        let s = self.participants.get_mut(&viewer).and_then(|v| v.subscriber.as_mut());
        let s = s.expect("checked above");
        if wanted.len() > s.video.len() && s.video.len() < MAX_VIDEO_SLOTS {
            // Grow in steps to avoid an offer for every person who joins.
            s.video_needed = wanted.len().next_multiple_of(4);
            let before = s.video.len();
            self.negotiate(ctx, viewer, false);
            if self.participants[&viewer].subscriber.as_ref().is_some_and(|s| s.video.len() > before) {
                // There are free slots now.
                return self.refresh(ctx, viewer, now);
            }
        }
        self.assign_audio(viewer, now);
        self.reallocate(ctx, viewer, now);
        self.send_slots(viewer);
    }

    /// Give the loudest speakers this viewer may hear a slot. True if anything changed.
    fn assign_audio(&mut self, viewer: u32, now: Instant) -> bool {
        let v = &self.participants[&viewer];
        let Some(s) = &v.subscriber else { return false };
        let n = s.audio.len();
        let mut wanted: [u32; 10] = [0; 10];
        let mut count = 0;
        for k in &self.media.ranked {
            if count == n {
                break;
            }
            if self.tracks.get(k).is_some_and(|t| demand_of(v, t).is_some()) {
                wanted[count] = *k;
                count += 1;
            }
        }
        let wanted = &wanted[..count];
        let mut changed = false;
        for k in wanted {
            let s = self.participants[&viewer].subscriber.as_ref().expect("checked above");
            if s.audio.iter().any(|s| s.track == Some(*k)) {
                continue;
            }
            let empty = s.audio.iter().position(|s| s.track.is_none());
            // Only a real voice may take a slot away. Background noise may not.
            let speaking = self.tracks[k].loudness.is_speaking(now);
            let index = empty.or_else(|| {
                let unwanted = |s: &Slot| s.track.is_some_and(|t| !wanted.contains(&t));
                speaking.then(|| s.audio.iter().position(unwanted)).flatten()
            });
            if let Some(index) = index {
                self.put_in_slot(viewer, TrackKind::Audio, index, *k);
                changed = true;
            }
        }
        changed
    }

    pub(super) fn send_slots(&mut self, viewer: u32) {
        let v = &self.participants[&viewer];
        let Some(s) = &v.subscriber else { return };
        let describe = |kind, slot: &Slot| {
            let track = slot.track.and_then(|k| self.tracks.get(&k));
            SlotMapping {
                mid: slot.mid.to_string(),
                kind,
                sid: track.map(|t| t.sid.clone()),
                identity: track.map(|t| self.participants[&t.owner].identity.clone()),
            }
        };
        let audio = s.audio.iter().map(|s| describe(TrackKind::Audio, s));
        let video = s.video.iter().map(|s| describe(TrackKind::Video, s));
        let slots = audio.chain(video).collect();
        let v = self.participants.get_mut(&viewer).expect("present");
        v.send(&ServerMessage::Slots { slots });
    }

    // ---------------------------------------------------------------- choosing layers

    fn priority(&self, t: &Track, size: (u32, u32)) -> u8 {
        let owner = &self.participants[&t.owner].identity;
        if t.source == TrackSource::ScreenShare {
            4
        } else if self.spotlight.as_ref() == Some(owner) || self.media.speakers.first() == Some(owner) {
            3
        } else if size.0 as u64 * size.1 as u64 > 480 * 270 {
            2
        } else {
            1
        }
    }

    fn reallocate(&mut self, ctx: &mut Ctx, viewer: u32, now: Instant) {
        let v = &self.participants[&viewer];
        let Some(s) = &v.subscriber else { return };
        let mut requests = vec![];
        let mut choices: Vec<(usize, Vec<usize>)> = vec![];
        for (i, slot) in s.video.iter().enumerate() {
            let Some(t) = slot.track.and_then(|k| self.tracks.get(&k)) else { continue };
            let Some(size) = demand_of(v, t).filter(|s| is_visible(Some(*s)) && !t.muted) else {
                choices.push((i, vec![]));
                continue;
            };
            let usable: Vec<usize> = (0..t.layers.len()).filter(|l| t.layers[*l].is_usable(now)).collect();
            let best = t.layer_for(size, now).unwrap_or(0) as usize;
            requests.push(Request {
                priority: self.priority(t, size),
                rates: t.rates(&usable, now),
                max_layer: usable.iter().rposition(|l| *l <= best).unwrap_or(0),
                current: slot.pick.current.and_then(|c| usable.iter().position(|l| *l == c as usize)),
            });
            choices.push((i, usable));
        }
        let audio = s.audio.iter().filter(|s| s.track.is_some()).count() as u64 * AUDIO_BITRATE;
        let used = requests.iter().filter_map(|r| r.rates.get(r.current?)).sum();
        let result = allocate(s.video_budget(audio, used, now), &requests);

        let picked = requests.iter().zip(&result.layers);
        let chosen: u64 = picked.filter_map(|(r, l)| r.rates.get((*l)?)).sum();
        let all_shown = result.layers.iter().all(Option::is_some);
        let mut layers = result.layers.into_iter();
        let mut notices = vec![];
        let v = self.participants.get_mut(&viewer).expect("present");
        let s = v.subscriber.as_mut().expect("checked above");
        for (i, usable) in choices {
            let slot = &mut s.video[i];
            let Some(track) = slot.track.and_then(|k| self.tracks.get(&k)) else { continue };
            let shown = !usable.is_empty();
            let layer = if shown { layers.next().flatten() } else { None };
            slot.pick.goal = layer.map(|l| usable[l] as u8);
            if let Some(l) = slot.pick.aim(&track.layers, now) {
                self.keyframes.push((track.key, l));
            }
            let paused = shown && layer.is_none();
            if slot.paused != paused {
                slot.paused = paused;
                notices.push(ServerMessage::TrackPaused { sid: track.sid.clone(), paused });
            }
        }

        // Let the estimator look for more bandwidth only while there is a use for it.
        let satisfied = result.next_step >= result.ideal && s.estimate >= result.ideal + audio;
        // Someone who is missing a video altogether can't afford a rest.
        let (minimum, desired) = if s.is_resting(now) && all_shown {
            (0, chosen + audio)
        } else {
            let minimum = if satisfied { 0 } else { result.next_step + audio };
            (minimum, result.ideal + audio + result.ideal / 5)
        };
        let moved = |a: u64, b: u64| a.abs_diff(b) > b / 10;
        if moved(minimum, s.bwe.0) || moved(desired, s.bwe.1) {
            s.bwe = (minimum, desired);
            let id = s.peer;
            if let Some(peer) = self.peers.get_mut(&id) {
                peer.rtc.bwe().set_bitrate(Bitrate::bps(minimum), Bitrate::bps(desired));
                self.settle(ctx, id);
            }
        }
        let v = self.participants.get_mut(&viewer).expect("present");
        for n in notices {
            v.send(&n);
        }
    }

    fn aim_all(&mut self, now: Instant) {
        for v in self.participants.values_mut() {
            let Some(s) = &mut v.subscriber else { continue };
            for slot in &mut s.video {
                if let Some(t) = slot.track.and_then(|k| self.tracks.get(&k))
                    && let Some(l) = slot.pick.aim(&t.layers, now)
                {
                    self.keyframes.push((t.key, l));
                }
            }
        }
        for tap in &mut self.taps {
            for (key, want) in &mut tap.demands {
                let Some(t) = self.tracks.get(key) else { continue };
                want.pick.goal = if t.muted { None } else { t.layer_for(want.size, now) };
                if let Some(l) = want.pick.aim(&t.layers, now).filter(|_| t.is_video()) {
                    self.keyframes.push((*key, l));
                }
            }
        }
    }

    /// Tell senders which layers anyone is using.
    fn update_wanted_layers(&mut self, now: Instant) {
        let mut messages = vec![];
        for t in self.tracks.values_mut().filter(|t| t.source.kind() == TrackKind::Video && !t.muted) {
            let mut bits = 0;
            for (viewer, slot) in &t.viewers {
                let s = self.participants.get(viewer).and_then(|v| v.subscriber.as_ref());
                bits |= s.and_then(|s| s.video.get(*slot as usize)).map_or(0, |s| s.pick.bits());
            }
            for tap in &self.taps {
                bits |= tap.demands.get(&t.key).map_or(0, |w| w.pick.bits());
            }
            if bits & !t.wanted != 0 {
                bits |= t.wanted;
            } else if bits != t.wanted {
                let since = *t.unwanted_since.get_or_insert(now);
                if now.duration_since(since) < LAYER_LINGER {
                    continue;
                }
            }
            t.unwanted_since = None;
            if bits == t.wanted {
                continue;
            }
            for (i, l) in t.layers.iter_mut().enumerate() {
                match (bits >> i & 1 != 0, t.wanted >> i & 1 != 0) {
                    (true, false) => l.wanted_since = Some(now),
                    (false, true) => l.wanted_since = None,
                    _ => {}
                }
            }
            t.wanted = bits;
            let rids = (0..t.layers.len()).filter(|i| bits >> i & 1 != 0);
            let rids = rids.map(|i| t.layers[i].info.rid.clone()).collect();
            messages.push((t.owner, ServerMessage::WantedLayers { sid: t.sid.clone(), rids }));
        }
        for (owner, m) in messages {
            if let Some(p) = self.participants.get_mut(&owner) {
                p.send(&m);
            }
        }
    }

    fn send_keyframe_requests(&mut self, ctx: &mut Ctx, now: Instant) {
        let mut asked = std::mem::take(&mut self.keyframes);
        asked.sort_unstable();
        asked.dedup();
        for (key, layer) in asked.drain(..) {
            let Some(t) = self.tracks.get_mut(&key) else { continue };
            let Some(l) = t.layers.get_mut(layer as usize) else { continue };
            let Some(ssrc) = l.ssrc else { continue };
            if l.keyframe_asked.is_some_and(|t| now.duration_since(t) < KEYFRAME_INTERVAL) {
                l.keyframe_owed = true;
                continue;
            }
            l.keyframe_asked = Some(now);
            l.keyframe_owed = false;
            let id = t.peer;
            let Some(peer) = self.peers.get_mut(&id) else { continue };
            if let Some(rx) = peer.rtc.direct_api().stream_rx(&ssrc.into()) {
                rx.request_keyframe(KeyframeRequestKind::Pli);
            }
            peer.mark(&mut self.dirty);
            self.settle(ctx, id);
        }
        self.keyframes = asked;
    }

    // ---------------------------------------------------------------- packets

    pub(super) fn on_events(&mut self, ctx: &mut Ctx, id: u64, events: &mut Vec<Event>, now: Instant) {
        for e in events.drain(..) {
            match e {
                Event::RtpPacket(p) => self.forward(ctx, id, p),
                Event::SenderFeedback(f) => {
                    let Some((track, layer)) = self.find_layer(id, f.mid, f.rid) else { continue };
                    let owner = self.tracks[&track].owner;
                    let info = f.sender_info;
                    let clock = &mut self.participants.get_mut(&owner).expect("owner present").clock;
                    clock.on_report(ctx.epoch, info.ntp_time, f.received_at);
                    let t = self.tracks.get_mut(&track).expect("found");
                    t.layers[layer].clock.on_report(info.ntp_time, info.rtp_time.numer() as u32);
                }
                Event::KeyframeRequest(r) => {
                    let Some(owner) = self.peers.get(&id).map(|p| p.owner) else { continue };
                    let s = self.participants.get(&owner).and_then(|p| p.subscriber.as_ref());
                    let slot = s.and_then(|s| s.video.iter().find(|s| s.mid == r.mid));
                    if let Some(slot) = slot
                        && let (Some(track), Some(layer)) = (slot.track, slot.pick.current)
                    {
                        self.keyframes.push((track, layer));
                    }
                }
                Event::EgressBitrateEstimate(kind) => {
                    let estimate = match kind {
                        BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. } => estimate,
                        _ => continue,
                    };
                    let Some(owner) = self.peers.get(&id).map(|p| p.owner) else { continue };
                    let s = self.participants.get_mut(&owner).and_then(|p| p.subscriber.as_mut());
                    if let Some(s) = s.filter(|s| s.peer == id) {
                        s.estimate = estimate.as_u64();
                        self.reallocate(ctx, owner, now);
                    }
                }
                Event::Connected => {
                    if let Some(p) = self.peers.get(&id) {
                        debug!(room = self.name, peer = id, direction = ?p.direction, "connected");
                        self.media.refresh.insert(p.owner);
                    }
                }
                Event::PeerStats(stats) => {
                    if let Some(p) = self.peers.get_mut(&id) {
                        let loss = match p.direction {
                            Direction::Publisher => stats.ingress_loss_fraction,
                            Direction::Subscriber => stats.egress_loss_fraction,
                        };
                        p.loss = loss.unwrap_or(0.0);
                        p.copies = red::copies_for(p.loss, p.copies);
                        p.rtt = stats.rtt.or(p.rtt);
                        p.best_rtt = p.rtt.min(p.best_rtt.or(p.rtt));
                        let delay = p.rtt.zip(p.best_rtt).map_or(Duration::ZERO, |(r, b)| r - b);
                        let owner = self.participants.get_mut(&p.owner);
                        let s = owner.and_then(|o| o.subscriber.as_mut());
                        if let Some(s) = s.filter(|s| s.peer == id) {
                            s.note_network(p.loss, delay, now);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn find_layer(&self, peer: u64, mid: Mid, rid: Option<Rid>) -> Option<(u32, usize)> {
        let owner = self.participants.get(&self.peers.get(&peer)?.owner)?;
        let t = owner.tracks.iter().find_map(|k| self.tracks.get(k).filter(|t| t.mid == mid))?;
        let layer = match rid {
            Some(rid) => t.layers.iter().position(|l| l.info.rid.as_str() == &*rid)?,
            None => 0,
        };
        Some((t.key, layer))
    }

    /// Which track and layer a packet belongs to.
    fn locate(&mut self, peer: u64, ssrc: u32) -> Option<(u32, u8)> {
        if let Some(found) = self.ssrcs.get(&(peer, ssrc)) {
            return Some(*found);
        }
        let mut api = self.peers.get_mut(&peer)?.rtc.direct_api();
        let rx = api.stream_rx(&ssrc.into())?;
        let (mid, rid) = (rx.mid(), rx.rid());
        // The library only asks again for streams with a separate repair stream. Sound has none.
        rx.suppress_nack(false);
        let (track, layer) = self.find_layer(peer, mid, rid)?;
        let l = &mut self.tracks.get_mut(&track)?.layers[layer];
        if let Some(old) = l.ssrc.replace(ssrc) {
            self.ssrcs.remove(&(peer, old));
        }
        l.clock = TrackClock::default();
        l.entrance = Entrance::default();
        self.ssrcs.insert((peer, ssrc), (track, layer as u8));
        Some((track, layer as u8))
    }

    fn forward(&mut self, ctx: &mut Ctx, from: u64, p: RtpPacket) {
        let Some((key, layer)) = self.locate(from, *p.header.ssrc) else { return };
        let Some(codec) = self.peers.get_mut(&from).and_then(|x| x.codec(p.header.payload_type)) else {
            return;
        };
        let now = p.timestamp;
        let Some(t) = self.tracks.get_mut(&key) else { return };
        let l = &mut t.layers[layer as usize];
        l.bytes += p.payload.len() as u64;
        l.last_packet = Some(now);
        l.skipped = None;
        let (seq, ts) = (*p.seq_no, p.header.timestamp);
        let sender = &self.participants[&t.owner].clock;
        let captured = l.clock.wallclock(sender, ctx.epoch, ts, codec.clock_rate(), now);
        let starts = l.entrance.opens(codec, seq, &p.payload);
        if p.header.marker {
            for (_, l) in t.layers.iter_mut().enumerate().filter(|(i, _)| *i != layer as usize) {
                l.skipped = Some(l.skipped.map_or((1, now), |(n, t)| (n + 1, t)));
            }
        }
        if t.muted {
            return;
        }
        let audio = codec == Codec::Opus;
        let ext = &p.header.ext_vals;
        if audio {
            // Without the level extension, tell speech from silence by packet size.
            let level = ext.audio_level.unwrap_or(if p.payload.len() > 20 { -30 } else { -127 });
            t.loudness.update(level, ext.voice_activity, now);
            t.history.push(seq, ts, p.payload.clone());
        }
        for tap in &mut self.taps {
            let Some(want) = tap.demands.get_mut(&key) else { continue };
            if want.pick.current != Some(layer) {
                if want.pick.target != Some(layer) || !starts {
                    continue;
                }
                want.pick.current = Some(layer);
            }
            let packet = TapPacket {
                track: key,
                codec,
                layer,
                seq,
                timestamp: ts,
                marker: p.header.marker,
                payload: p.payload.clone(),
                captured,
            };
            tap.send(TapEvent::Media(packet));
        }

        let ext_vals = ExtensionValues {
            audio_level: ext.audio_level,
            voice_activity: ext.voice_activity,
            ..Default::default()
        };
        let mut events = vec![];
        for (viewer, index) in &t.viewers {
            let Some(v) = self.participants.get_mut(viewer) else { continue };
            let Some(s) = &mut v.subscriber else { continue };
            let Some(peer) = self.peers.get_mut(&s.peer) else { continue };
            let slots = if audio { &mut s.audio } else { &mut s.video };
            let Some(slot) = slots.get_mut(*index as usize) else { continue };
            let mut copies = peer.copies;
            if slot.pick.current != Some(layer) {
                let can_start =
                    slot.pick.target == Some(layer) && starts && slot.ready && peer.rtc.is_connected();
                if !can_start {
                    continue;
                }
                slot.munger.switch(codec, seq, ts, captured, &p.payload);
                slot.pick.current = Some(layer);
                copies = 0;
            }
            let Some(m) = slot.munger.map(codec, seq, ts, captured, &p.payload) else { continue };
            let Some(pt) = peer.pt(codec) else { continue };
            let red = peer.red.filter(|_| audio && copies > 0);
            let packed = red.and_then(|red| Some((red, t.history.with_copies(copies, *pt)?)));
            let (pt, payload) = packed.unwrap_or_else(|| (pt, p.payload.clone()));
            {
                let mut api = peer.rtc.direct_api();
                let Some(tx) = api.stream_tx_by_mid(slot.mid, None) else { continue };
                let mut w = RtpWrite::new(pt, m.seq.into(), m.ts, captured, payload)
                    .marker(p.header.marker)
                    .nackable(!audio)
                    .ext_vals(ext_vals.clone());
                if let Some(patch) = m.vp8_patch {
                    w = w.vp8_patch(patch);
                }
                tx.write_rtp(w);
            }
            peer.mark(&mut self.dirty);
            peer.drain(ctx, &mut events);
            self.media.late.extend(events.drain(..).map(|e| (s.peer, e)));
        }
    }

    /// Finish a change to a connection. str0m must be drained after each one.
    fn settle(&mut self, ctx: &mut Ctx, id: u64) {
        let Some(peer) = self.peers.get_mut(&id) else { return };
        let mut events = vec![];
        peer.drain(ctx, &mut events);
        self.media.late.extend(events.into_iter().map(|e| (id, e)));
    }

    pub(super) fn close_peer(&mut self, ctx: &mut Ctx, id: u64) {
        if let Some(mut peer) = self.peers.remove(&id) {
            peer.close(ctx);
        }
        self.ssrcs.retain(|(peer, _), _| *peer != id);
    }

    // ---------------------------------------------------------------- recordings

    pub(super) fn on_tap(&mut self, id: &str, cmd: TapCommand) {
        let Some(tap) = self.taps.iter_mut().find(|t| t.id == id) else { return };
        match cmd {
            TapCommand::Demands(list) => {
                let mut old = std::mem::take(&mut tap.demands);
                for d in list {
                    let Some(size) = d.size.filter(|_| self.tracks.contains_key(&d.track)) else {
                        continue;
                    };
                    let pick = old.remove(&d.track).map(|w| w.pick).unwrap_or_default();
                    tap.demands.insert(d.track, TapWant { size, pick });
                }
                self.aim_all(Instant::now());
            }
            TapCommand::Keyframe(track) => {
                if let Some(layer) = tap.demands.get(&track).and_then(|w| w.pick.current) {
                    self.keyframes.push((track, layer));
                }
            }
            TapCommand::Changed(info) => self.update_recording(*info),
        }
    }

    // ---------------------------------------------------------------- periodic

    pub(super) fn media_tick(&mut self, ctx: &mut Ctx, now: Instant) {
        self.media.ticks += 1;
        let every = |n: u64| self.media.ticks.is_multiple_of(n);
        let (twice_a_second, each_second) = (every(5), every(10));

        self.update_speakers(now);
        if twice_a_second {
            for l in self.tracks.values_mut().flat_map(|t| &mut t.layers) {
                let rate = std::mem::take(&mut l.bytes) as f64 * 8.0 * 2.0;
                if l.last_packet.is_none_or(|t| now.saturating_duration_since(t) > LAYER_PAUSE) {
                    continue;
                }
                l.bitrate = if l.bitrate == 0.0 { rate } else { l.bitrate * 0.7 + rate * 0.3 };
            }
        }
        if each_second {
            for key in self.participants.keys().copied().collect::<Vec<_>>() {
                self.reallocate(ctx, key, now);
            }
            self.update_quality(now);
        }
        self.aim_all(now);
        self.update_wanted_layers(now);
        for t in self.tracks.values() {
            for (i, _) in t.layers.iter().enumerate().filter(|(_, l)| l.keyframe_owed) {
                self.keyframes.push((t.key, i as u8));
            }
        }
        self.drop_dead_peers(ctx, now);
    }

    fn update_speakers(&mut self, now: Instant) {
        for k in &self.media.ranked {
            if let Some(t) = self.tracks.get_mut(k) {
                t.loudness.tick(now);
            }
        }
        let n = self.config.audio_slots as usize;
        let audible = &self.media.ranked[..self.media.ranked.len().min(n)];
        let levels = self.media.ranked.iter().filter_map(|k| {
            let t = self.tracks.get(k)?;
            Some((*k, t.loudness.clone()))
        });
        let ranked = speakers::loudest(levels, audible, usize::MAX, now);
        self.media.ranked = ranked;
        for viewer in self.participants.keys().copied().collect::<Vec<_>>() {
            if self.assign_audio(viewer, now) {
                self.send_slots(viewer);
            }
        }

        let mut speaking: Vec<(u32, f32)> = vec![];
        for t in self.media.ranked.iter().filter_map(|k| self.tracks.get(k)) {
            if t.source == TrackSource::Microphone && t.loudness.is_speaking(now) {
                speaking.push((t.owner, t.loudness.normalised()));
            }
        }
        let names: Vec<String> =
            speaking.iter().map(|(k, _)| self.participants[k].identity.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        let mut before = self.media.speakers.clone();
        before.sort_unstable();
        let changed = sorted != before;
        if changed || !names.is_empty() {
            let levels: Vec<_> = names.iter().cloned().zip(speaking.iter().map(|s| s.1)).collect();
            self.tap_event(|| TapEvent::Speakers(levels.clone()));
        }
        // Level meters are for small rooms. Large ones only hear about changes.
        let meters = !names.is_empty() && self.participants.len() <= 50 && self.media.ticks % 3 == 0;
        self.media.speakers = names;
        if !changed && !meters {
            return;
        }
        let message = |visible: &dyn Fn(u32) -> bool| {
            let speakers = speaking
                .iter()
                .filter(|(k, _)| visible(*k))
                .map(|(k, level)| Speaker { identity: self.participants[k].identity.clone(), level: *level });
            super::encode(&ServerMessage::ActiveSpeakers { speakers: speakers.collect() })
        };
        let everyone = message(&|_| true);
        let mut custom = vec![];
        for v in self.participants.values() {
            let sees = |k: u32| k == v.key || v.sees.contains(&k);
            if !speaking.iter().all(|(k, _)| sees(*k)) {
                custom.push((v.key, message(&sees)));
            }
        }
        for v in self.participants.values_mut() {
            let own = custom.iter().find(|(k, _)| *k == v.key).map(|(_, m)| m);
            v.send_text(own.unwrap_or(&everyone));
        }
    }

    fn update_quality(&mut self, now: Instant) {
        use ConnectionQuality::*;
        let mut changed = vec![];
        for p in self.participants.values_mut() {
            let mut worst = Excellent;
            let ids = p.publisher.into_iter().chain(p.subscriber.as_ref().map(|s| s.peer));
            for peer in ids.filter_map(|id| self.peers.get(&id)) {
                let slow = peer.rtt.is_some_and(|r| r > Duration::from_millis(400));
                let q = match peer.loss {
                    _ if peer.lost_since.is_some_and(|t| now.duration_since(t).as_secs() > 1) => Lost,
                    l if l > 0.08 => Poor,
                    l if l > 0.02 || slow => Good,
                    _ => Excellent,
                };
                worst = if (q as u8) > worst as u8 { q } else { worst };
            }
            if worst != p.quality {
                p.quality = worst;
                changed.push((p.key, p.identity.clone(), worst));
            }
        }
        for (key, identity, quality) in changed {
            self.broadcast_about(key, &ServerMessage::ConnectionQuality { identity, quality });
        }
    }

    fn drop_dead_peers(&mut self, ctx: &mut Ctx, now: Instant) {
        let dead: Vec<(u64, u32, Direction)> = self
            .peers
            .values()
            .filter(|p| p.dead || p.lost_since.is_some_and(|t| now.duration_since(t) > PEER_TIMEOUT))
            .map(|p| (p.id, p.owner, p.direction))
            .collect();
        for (id, owner, direction) in dead {
            self.close_peer(ctx, id);
            let Some(p) = self.participants.get_mut(&owner) else { continue };
            debug!(room = self.name, identity = p.identity, ?direction, "connection lost");
            match direction {
                Direction::Publisher if p.publisher == Some(id) => {
                    p.publisher = None;
                    for t in p.tracks.clone() {
                        self.unpublish(t);
                    }
                }
                Direction::Subscriber if p.subscriber.as_ref().is_some_and(|s| s.peer == id) => {
                    p.subscriber = None;
                    self.release_slots(owner);
                }
                _ => {}
            }
        }
    }

    /// Finish the work of a batch of messages: catch up on changes, then send.
    pub fn flush(&mut self, ctx: &mut Ctx, now: Instant) {
        loop {
            for viewer in std::mem::take(&mut self.media.refresh) {
                self.refresh(ctx, viewer, now);
            }
            if !self.keyframes.is_empty() {
                self.send_keyframe_requests(ctx, now);
            }
            let mut events = std::mem::take(&mut self.scratch);
            if let Some(id) = self.dirty.pop() {
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.dirty = false;
                    peer.timeout(ctx, now, &mut events);
                }
                self.on_events(ctx, id, &mut events, now);
            } else if let Some((id, e)) = self.media.late.pop() {
                events.push(e);
                self.on_events(ctx, id, &mut events, now);
            } else if self.media.refresh.is_empty() && self.keyframes.is_empty() {
                self.scratch = events;
                return;
            }
            self.scratch = events;
        }
    }
}
