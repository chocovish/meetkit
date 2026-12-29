//! One WebRTC connection.

use std::collections::BinaryHeap;
use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use meetkit_protocol::VideoCodec;
use str0m::bwe::Bitrate;
use str0m::config::DtlsCert;
use str0m::format::Codec as RtcCodec;
use str0m::media::Pt;
use str0m::net::Receive;
use str0m::rtp::{Extension, ExtensionMap};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};
use tracing::debug;

use crate::forward::Codec;
use crate::net::{Net, Packet, Route};
use crate::shard::ShardSender;
use crate::FxHashMap;

/// First guess at a viewer's bandwidth. Probing corrects it within a second or two.
pub const INITIAL_BITRATE: u64 = 1_500_000;

/// Everything rooms on one worker share.
pub(crate) struct Ctx {
    pub net: Arc<Net>,
    pub shard: ShardSender,
    pub cert: DtlsCert,
    /// Zero point for media clocks.
    pub epoch: Instant,
    pub peer_rooms: FxHashMap<u64, u64>,
    pub timers: BinaryHeap<Reverse<(Instant, u64)>>,
    pub next_peer: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// The participant sends to us.
    Publisher,
    /// We send to the participant.
    Subscriber,
}

pub(crate) struct Peer {
    pub id: u64,
    pub rtc: Rtc,
    pub direction: Direction,
    pub owner: u32,
    pub route: Route,
    ufrags: Vec<String>,
    /// Earliest entry in the worker's timer heap.
    scheduled: Option<Instant>,
    next_timeout: Instant,
    pub connected: bool,
    pub lost_since: Option<Instant>,
    pub dead: bool,
    /// Has media written since the last flush.
    pub dirty: bool,
    pub loss: f32,
    /// Payload type for sound with copies of earlier packets, if the other side takes it.
    pub red: Option<Pt>,
    /// How many earlier packets to repeat with each sound packet.
    pub copies: u8,
    pub rtt: Option<Duration>,
    /// The lowest seen, so without any queues on the way.
    pub best_rtt: Option<Duration>,
    pts: Vec<(Codec, Pt)>,
}

impl Peer {
    pub fn new(
        ctx: &mut Ctx,
        room: u64,
        owner: u32,
        direction: Direction,
        codecs: &[VideoCodec],
        now: Instant,
    ) -> Self {
        // No video orientation: without it browsers rotate phone video before sending, so nobody
        // downstream has to.
        let mut extensions = ExtensionMap::empty();
        extensions.set(1, Extension::AudioLevel);
        extensions.set(3, Extension::TransportSequenceNumber);
        extensions.set(4, Extension::RtpMid);
        extensions.set(10, Extension::RtpStreamId);
        extensions.set(11, Extension::RepairedRtpStreamId);
        let mut config = Rtc::builder()
            .set_rtp_mode(true)
            .set_extension_map(extensions)
            // As the side with a fixed address we only need to answer checks. That is less work
            // per connection. Hosts without incoming UDP must send checks to open a path.
            .set_ice_lite(!ctx.net.sends_checks)
            .set_dtls_cert(ctx.cert.clone())
            .set_stats_interval(Some(Duration::from_secs(1)))
            .clear_codecs()
            .enable_opus(true, direction == Direction::Subscriber);
        if direction == Direction::Publisher {
            // Ask again for lost sound, if the browser agrees to it.
            config.codec_config().iter_mut().for_each(|p| p.set_fb_nack(true));
        }
        for codec in codecs {
            let c = config.codec_config();
            match codec {
                VideoCodec::H264 => {
                    // Constrained baseline first: every browser and our recorder decode it.
                    c.add_h264(102.into(), Some(103.into()), true, 0x42e01f);
                    c.add_h264(104.into(), Some(105.into()), true, 0x42001f);
                }
                VideoCodec::Vp8 => c.enable_vp8(true),
            }
        }
        if direction == Direction::Subscriber {
            config = config.enable_bwe(Some(Bitrate::bps(INITIAL_BITRATE)));
        }

        let mut rtc = config.build(now);
        for c in ctx.net.candidates() {
            rtc.add_local_candidate(c);
        }
        let id = ctx.next_peer.fetch_add(1, Relaxed);
        ctx.peer_rooms.insert(id, room);
        let route =
            Route { peer: id, shard: ctx.shard.clone(), alive: Arc::new(AtomicBool::new(true)) };
        let mut peer = Self {
            id,
            rtc,
            direction,
            owner,
            route,
            ufrags: vec![],
            scheduled: None,
            next_timeout: now,
            connected: false,
            lost_since: None,
            dead: false,
            dirty: false,
            loss: 0.0,
            rtt: None,
            best_rtt: None,
            pts: vec![],
            red: None,
            copies: 0,
        };
        peer.refresh_ufrag(ctx);
        peer
    }

    /// Accept packets for the current ICE credentials. Older ones keep working during a restart.
    pub fn refresh_ufrag(&mut self, ctx: &Ctx) {
        let ufrag = self.rtc.direct_api().local_ice_credentials().ufrag;
        if !self.ufrags.contains(&ufrag) {
            ctx.net.register(ufrag.clone(), self.route.clone());
            self.ufrags.push(ufrag);
        }
        if self.ufrags.len() > 3 {
            ctx.net.unregister(&self.ufrags.remove(0));
        }
    }

    pub fn close(&mut self, ctx: &mut Ctx) {
        let _ = self.rtc.close();
        self.drain(ctx, &mut vec![]);
        self.route.alive.store(false, Relaxed);
        for u in self.ufrags.drain(..) {
            ctx.net.unregister(&u);
        }
        ctx.peer_rooms.remove(&self.id);
        self.dead = true;
    }

    pub fn receive(&mut self, ctx: &mut Ctx, p: &Packet, events: &mut Vec<Event>) {
        let Ok(r) = Receive::new(p.proto, p.source, p.destination, &p.data) else { return };
        let input = Input::Receive(p.at, r);
        if !self.rtc.accepts(&input) {
            return;
        }
        if let Err(e) = self.rtc.handle_input(input) {
            debug!(peer = self.id, "connection failed: {e}");
            self.dead = true;
            return;
        }
        self.drain(ctx, events);
    }

    pub fn timeout(&mut self, ctx: &mut Ctx, now: Instant, events: &mut Vec<Event>) {
        if self.dead {
            return;
        }
        if let Err(e) = self.rtc.handle_input(Input::Timeout(now)) {
            debug!(peer = self.id, "connection failed: {e}");
            self.dead = true;
            return;
        }
        self.drain(ctx, events);
    }

    /// Send what is queued and collect events. str0m requires this after every change.
    pub fn drain(&mut self, ctx: &mut Ctx, events: &mut Vec<Event>) {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    self.next_timeout = t;
                    break;
                }
                Ok(Output::Transmit(t)) => ctx.net.send(&t, &self.route),
                Ok(Output::Event(e)) => {
                    if let Event::IceConnectionStateChange(state) = &e {
                        self.on_ice(*state);
                    }
                    events.push(e);
                }
                Err(e) => {
                    debug!(peer = self.id, "connection failed: {e}");
                    self.dead = true;
                    return;
                }
            }
        }
        if !self.rtc.is_alive() {
            self.dead = true;
            return;
        }
        if self.scheduled.is_none_or(|s| self.next_timeout < s) {
            self.scheduled = Some(self.next_timeout);
            ctx.timers.push(Reverse((self.next_timeout, self.id)));
        }
    }

    /// Called when a timer entry fires. True if the connection really is due.
    pub fn timer_due(&mut self, ctx: &mut Ctx, entry: Instant, now: Instant) -> bool {
        if self.scheduled != Some(entry) {
            return false;
        }
        self.scheduled = None;
        if self.next_timeout <= now {
            return true;
        }
        self.scheduled = Some(self.next_timeout);
        ctx.timers.push(Reverse((self.next_timeout, self.id)));
        false
    }

    fn on_ice(&mut self, state: IceConnectionState) {
        match state {
            IceConnectionState::Connected | IceConnectionState::Completed => {
                self.connected = true;
                self.lost_since = None;
            }
            IceConnectionState::Disconnected => {
                self.connected = false;
                self.lost_since.get_or_insert_with(Instant::now);
            }
            _ => {}
        }
    }

    /// Queue this for the next flush.
    pub fn mark(&mut self, dirty: &mut Vec<u64>) {
        if !self.dirty {
            self.dirty = true;
            dirty.push(self.id);
        }
    }

    /// Payload type the other side agreed to for `codec`.
    pub fn pt(&mut self, codec: Codec) -> Option<Pt> {
        if self.pts.is_empty() {
            for p in self.rtc.codec_config().params() {
                let c = match p.spec().codec {
                    RtcCodec::Opus => Codec::Opus,
                    RtcCodec::H264 => Codec::H264,
                    RtcCodec::Vp8 => Codec::Vp8,
                    _ => continue,
                };
                self.pts.push((c, p.pt()));
                self.red = self.red.or(p.red());
            }
        }
        self.pts.iter().find(|(c, _)| *c == codec).map(|(_, pt)| *pt)
    }

    pub fn codec(&mut self, pt: Pt) -> Option<Codec> {
        self.pt(Codec::Opus);
        self.pts.iter().find(|(_, p)| *p == pt).map(|(c, _)| *c)
    }

    /// Forget cached payload types after a negotiation.
    pub fn renegotiated(&mut self) {
        self.pts.clear();
        self.red = None;
    }
}
