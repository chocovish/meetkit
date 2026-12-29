//! The bot's WebRTC connections.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use meetkit_openh264::openh264;
use meetkit_protocol::*;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource;
use parking_lot::Mutex;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{
    Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Rid, Simulcast, SimulcastLayer,
};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};

use crate::media::{Clip, Colour, FPS};
use crate::{Command, Options, Publish, Signal, State};

enum Socket {
    Udp(UdpSocket),
    Tcp(mpsc::Sender<Vec<u8>>),
}

type Incoming = (bool, SocketAddr, SocketAddr, Vec<u8>);

struct Conn {
    rtc: Rtc,
    socket: Socket,
    local: SocketAddr,
    timeout: Instant,
    publisher: bool,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Conn {
    async fn open(publisher: bool, options: &Options, incoming: mpsc::Sender<Incoming>) -> io::Result<Self> {
        let mut rtc = Rtc::builder().set_stats_interval(None).enable_bwe(None).build(Instant::now());
        let (socket, local, reader) = if let Some(server) = options.tcp {
            let stream = TcpStream::connect(server).await?;
            stream.set_nodelay(true)?;
            let local = stream.local_addr()?;
            let c = Candidate::builder().tcp().host(local).tcptype(TcpType::Active).build();
            rtc.add_local_candidate(c.map_err(io::Error::other)?);
            let (mut read, mut write) = stream.into_split();
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(1_000);
            tokio::spawn(async move {
                while let Some(p) = rx.recv().await {
                    let mut framed = (p.len() as u16).to_be_bytes().to_vec();
                    framed.extend(p);
                    if write.write_all(&framed).await.is_err() {
                        break;
                    }
                }
            });
            let reader = tokio::spawn(async move {
                while let Ok(len) = read.read_u16().await {
                    let mut data = vec![0; len as usize];
                    if read.read_exact(&mut data).await.is_err() {
                        break;
                    }
                    if incoming.send((publisher, server, local, data)).await.is_err() {
                        break;
                    }
                }
            });
            (Socket::Tcp(tx), local, reader)
        } else {
            // Talk to servers on this machine over loopback, and to others from any address.
            let ip = options.bind.unwrap_or(std::net::Ipv4Addr::LOCALHOST.into());
            let socket = std::net::UdpSocket::bind((ip, 0))?;
            socket.set_nonblocking(true)?;
            let local = socket.local_addr()?;
            rtc.add_local_candidate(Candidate::host(local, "udp").map_err(io::Error::other)?);
            let read = UdpSocket::from_std(socket.try_clone()?)?;
            let reader = tokio::spawn(async move {
                let mut buf = vec![0; 2_000];
                loop {
                    // Windows reports ICMP errors here. They don't matter.
                    let Ok((len, from)) = read.recv_from(&mut buf).await else { continue };
                    if incoming.send((publisher, from, local, buf[..len].to_vec())).await.is_err() {
                        break;
                    }
                }
            });
            (Socket::Udp(UdpSocket::from_std(socket)?), local, reader)
        };
        Ok(Self { rtc, socket, local, timeout: Instant::now(), publisher, reader })
    }

    fn drain(&mut self, events: &mut Vec<(bool, Event)>, sent: &mut u64) {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    self.timeout = t;
                    return;
                }
                Ok(Output::Transmit(t)) => {
                    *sent += t.contents.len() as u64;
                    match &self.socket {
                        Socket::Udp(s) => drop(s.try_send_to(&t.contents, t.destination)),
                        Socket::Tcp(tx) => drop(tx.try_send(t.contents.to_vec())),
                    }
                }
                Ok(Output::Event(e)) => events.push((self.publisher, e)),
                Err(_) => {
                    self.timeout = Instant::now() + Duration::from_secs(3_600);
                    return;
                }
            }
        }
    }
}

struct Sender {
    mid: Mid,
    media: Publish,
    /// Per layer: next frame, and whether the server wants it.
    layers: Vec<(Option<Rid>, usize, bool)>,
    muted: bool,
}

pub(crate) struct Runner {
    identity: String,
    signal: Signal,
    options: Options,
    state: Arc<Mutex<State>>,
    notify: watch::Sender<()>,
    publisher: Option<Conn>,
    subscriber: Option<Conn>,
    pending: Option<SdpPendingOffer>,
    senders: Vec<Sender>,
    /// How many layers of each video there is bandwidth for.
    keep_layers: usize,
    decoders: HashMap<Mid, Decoder>,
    incoming: mpsc::Sender<Incoming>,
    incoming_rx: Option<mpsc::Receiver<Incoming>>,
    events: Vec<(bool, Event)>,
    started: Instant,
    audio_ticks: u64,
    video_ticks: u64,
}

impl Runner {
    pub fn new(
        identity: String,
        signal: Signal,
        options: Options,
        state: Arc<Mutex<State>>,
        notify: watch::Sender<()>,
    ) -> Self {
        let (incoming, incoming_rx) = mpsc::channel(4_000);
        Self {
            identity,
            signal,
            options,
            state,
            notify,
            publisher: None,
            subscriber: None,
            pending: None,
            senders: vec![],
            keep_layers: usize::MAX,
            decoders: Default::default(),
            incoming,
            incoming_rx: Some(incoming_rx),
            events: vec![],
            started: Instant::now(),
            audio_ticks: 0,
            video_ticks: 0,
        }
    }

    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut incoming = self.incoming_rx.take().expect("run once");
        loop {
            let audio_at = self.started + Duration::from_millis(20) * self.audio_ticks as u32;
            let video_at = self.started + Duration::from_secs(self.video_ticks) / FPS;
            let mut wake = audio_at.min(video_at);
            for c in [&self.publisher, &self.subscriber].into_iter().flatten() {
                wake = wake.min(c.timeout);
            }
            tokio::select! {
                biased;
                c = commands.recv() => match c {
                    None | Some(Command::Stop) => return,
                    Some(Command::Restart { fresh }) => self.restart(fresh).await,
                    Some(Command::KeepLayers(n)) => self.keep_layers = n,
                },
                m = self.signal.rx.recv() => match m {
                    Some(text) => {
                        let m: ServerMessage = serde_json::from_str(&text)
                            .unwrap_or_else(|e| panic!("bad server message {text}: {e}"));
                        self.on_message(m).await;
                    }
                    None => {
                        self.state.lock().disconnected.get_or_insert(DisconnectReason::ConnectionLost);
                        self.notify.send_replace(());
                        return;
                    }
                },
                Some((publisher, from, to, data)) = incoming.recv() => {
                    let conn = if publisher { &mut self.publisher } else { &mut self.subscriber };
                    if let Some(c) = conn && c.local == to {
                        let proto = if self.options.tcp.is_some() { Protocol::Tcp } else { Protocol::Udp };
                        if let Ok(r) = Receive::new(proto, from, to, &data) {
                            let input = Input::Receive(Instant::now(), r);
                            if c.rtc.accepts(&input) {
                                let _ = c.rtc.handle_input(input);
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(wake.into()) => {}
            }
            let now = Instant::now();
            while self.started + Duration::from_millis(20) * self.audio_ticks as u32 <= now {
                self.send_audio(now);
                self.audio_ticks += 1;
            }
            while self.started + Duration::from_secs(self.video_ticks) / FPS <= now {
                self.send_video(now);
                self.video_ticks += 1;
            }
            self.pump(now);
        }
    }

    fn pump(&mut self, now: Instant) {
        let mut sent = 0;
        for c in [&mut self.publisher, &mut self.subscriber].into_iter().flatten() {
            c.drain(&mut self.events, &mut sent);
            let _ = c.rtc.handle_input(Input::Timeout(now));
            c.drain(&mut self.events, &mut sent);
        }
        let events = std::mem::take(&mut self.events);
        let mut state = self.state.lock();
        state.sent_bytes += sent;
        let news = !events.is_empty();
        drop(state);
        for (publisher, e) in events {
            self.on_event(publisher, e);
        }
        if news {
            self.notify.send_replace(());
        }
    }

    fn send(&self, message: ClientMessage) {
        let _ = self.signal.tx.send(ClientEnvelope { id: None, message });
    }

    async fn restart(&mut self, fresh: bool) {
        if fresh {
            self.subscriber = None;
            self.publish(true).await;
        } else if let Some(p) = &mut self.publisher {
            let mut api = p.rtc.sdp_api();
            api.ice_restart(true);
            if let Some((offer, pending)) = api.apply() {
                self.pending = Some(pending);
                let sdp = offer.to_sdp_string();
                self.send(ClientMessage::Publish { sdp, tracks: vec![], fresh: false });
            }
        }
        self.send(ClientMessage::RestartIce { fresh });
    }

    async fn publish(&mut self, fresh: bool) {
        if self.options.publish.is_empty() {
            return;
        }
        let mut conn = match Conn::open(true, &self.options, self.incoming.clone()).await {
            Ok(c) => c,
            Err(e) => return tracing::error!("{}: {e}", self.identity),
        };
        self.senders.clear();
        let mut tracks = vec![];
        let mut api = conn.rtc.sdp_api();
        for media in &self.options.publish {
            let (mid, layers, source, info) = match media {
                Publish::Audio { source, .. } => {
                    let mid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
                    (mid, vec![(None, 0, true)], *source, vec![])
                }
                Publish::Video { source, layers } => {
                    let names = ["q", "h", "f"];
                    let simulcast = (layers.len() > 1).then(|| {
                        let mut s = Simulcast::new();
                        for n in &names[..layers.len()] {
                            s.add_send_layer(SimulcastLayer::new(n));
                        }
                        s
                    });
                    let many = simulcast.is_some();
                    let mid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, simulcast);
                    let rid = |i: usize| many.then(|| Rid::from(names[i]));
                    let info = layers.iter().enumerate().map(|(i, c)| Layer {
                        rid: if many { names[i].into() } else { String::new() },
                        width: c.width,
                        height: c.height,
                        max_bitrate: 0,
                    });
                    let state = (0..layers.len()).map(|i| (rid(i), 0, true)).collect();
                    (mid, state, *source, info.collect())
                }
            };
            tracks.push(PublishTrack {
                mid: mid.to_string(),
                source,
                name: None,
                muted: false,
                layers: info,
            });
            self.senders.push(Sender { mid, media: media.clone(), layers, muted: false });
        }
        let (offer, pending) = api.apply().expect("media was added");
        self.pending = Some(pending);
        self.publisher = Some(conn);
        self.send(ClientMessage::Publish { sdp: offer.to_sdp_string(), tracks, fresh });
    }

    async fn on_message(&mut self, m: ServerMessage) {
        self.state.lock().apply(&m);
        match &m {
            ServerMessage::Joined(j) if !j.resumed => self.publish(false).await,
            ServerMessage::PublisherAnswer { sdp, .. } => {
                let answer = SdpAnswer::from_sdp_string(sdp).expect("valid answer");
                if let (Some(c), Some(pending)) = (&mut self.publisher, self.pending.take()) {
                    c.rtc.sdp_api().accept_answer(pending, answer).expect("answer accepted");
                }
            }
            ServerMessage::SubscriberOffer { offer_id, sdp, fresh } => {
                if *fresh || self.subscriber.is_none() {
                    self.decoders.clear();
                    match Conn::open(false, &self.options, self.incoming.clone()).await {
                        Ok(c) => self.subscriber = Some(c),
                        Err(e) => return tracing::error!("{}: {e}", self.identity),
                    }
                }
                let c = self.subscriber.as_mut().expect("just opened");
                let offer = SdpOffer::from_sdp_string(sdp).expect("valid offer");
                let answer = c.rtc.sdp_api().accept_offer(offer).expect("offer accepted");
                let sdp = answer.to_sdp_string();
                self.send(ClientMessage::Answer { offer_id: *offer_id, sdp });
            }
            ServerMessage::WantedLayers { sid, rids } => {
                let mid = self.my_mid(sid);
                for s in self.senders.iter_mut().filter(|s| Some(s.mid) == mid) {
                    for (rid, _, wanted) in &mut s.layers {
                        let name = rid.as_ref().map(|r| r.to_string()).unwrap_or_default();
                        let now = rids.contains(&name);
                        // A stopped encoder starts again with a keyframe.
                        *wanted = now;
                    }
                }
            }
            ServerMessage::ForceMuted { sid, .. } => {
                let mid = self.my_mid(sid);
                for s in self.senders.iter_mut().filter(|s| Some(s.mid) == mid) {
                    s.muted = true;
                }
            }
            _ => {}
        }
        self.state.lock().messages.push(m);
        self.notify.send_replace(());
    }

    fn my_mid(&self, sid: &str) -> Option<Mid> {
        let state = self.state.lock();
        state.my_tracks.iter().rev().find(|t| t.sid == sid).map(|t| Mid::from(t.mid.as_str()))
    }

    fn on_event(&mut self, publisher: bool, e: Event) {
        match e {
            Event::Connected => {
                let mut s = self.state.lock();
                if publisher { s.publisher_connected = true } else { s.subscriber_connected = true }
            }
            Event::KeyframeRequest(r) => {
                for s in self.senders.iter_mut().filter(|s| s.mid == r.mid) {
                    let Publish::Video { layers, .. } = &s.media else { continue };
                    for (i, (rid, next, _)) in s.layers.iter_mut().enumerate() {
                        if r.rid.is_none() || *rid == r.rid {
                            *next = next_keyframe(&layers[i], *next);
                        }
                    }
                }
            }
            Event::MediaData(d) => {
                let mid = d.mid.to_string();
                let mut state = self.state.lock();
                let sid = state.slots.iter().find(|s| s.mid == mid).and_then(|s| s.sid.clone());
                let Some(sid) = sid else { return };
                let r = state.received.entry(sid).or_default();
                r.frames += 1;
                r.bytes += d.data.len() as u64;
                r.last = Some(d.network_time);
                r.gaps += !d.contiguous as u64;
                if !self.options.decode || d.params.spec().codec != str0m::format::Codec::H264 {
                    return;
                }
                let decoder = self.decoders.entry(d.mid).or_insert_with(|| {
                    Decoder::with_api_config(openh264().expect("OpenH264"), DecoderConfig::new())
                        .expect("decoder")
                });
                match decoder.decode(&d.data) {
                    Ok(Some(p)) => {
                        let (w, h) = p.dimensions();
                        let (sy, su, sv) = p.strides();
                        let c = Colour(
                            p.y()[h / 2 * sy + w / 2],
                            p.u()[h / 4 * su + w / 4],
                            p.v()[h / 4 * sv + w / 4],
                        );
                        r.picture = Some((w, h, c));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        r.decode_errors += 1;
                        drop(state);
                        if let Some(c) = &mut self.subscriber
                            && let Some(mut w) = c.rtc.writer(d.mid)
                        {
                            let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn send_audio(&mut self, now: Instant) {
        let Some(c) = self.publisher.as_mut().filter(|c| c.rtc.is_connected()) else { return };
        let mut sent = 0;
        for s in self.senders.iter().filter(|s| !s.muted) {
            let Publish::Audio { tone, .. } = &s.media else { continue };
            let i = (self.audio_ticks % 50) as usize;
            let packet = tone.0[i].clone();
            let Some(mut w) = c.rtc.writer(s.mid) else { continue };
            let Some(pt) = w.payload_params().next().map(|p| p.pt()) else { continue };
            // The real level of the packet is close to its size for these signals.
            let level = if packet.len() > 40 { -15 } else { -90 };
            w = w.audio_level(level, level > -50);
            let time = MediaTime::new(self.audio_ticks * 960, Frequency::FORTY_EIGHT_KHZ);
            let _ = w.write(pt, now, time, packet);
            c.drain(&mut self.events, &mut sent);
        }
    }

    fn send_video(&mut self, now: Instant) {
        let Some(c) = self.publisher.as_mut().filter(|c| c.rtc.is_connected()) else { return };
        let mut sent = 0;
        let second = (self.video_ticks % FPS as u64) as usize;
        for s in self.senders.iter_mut().filter(|s| !s.muted) {
            let Publish::Video { layers, .. } = &s.media else { continue };
            for (n, (clip, (rid, next, wanted))) in layers.iter().zip(&mut s.layers).enumerate() {
                if !*wanted || n >= self.keep_layers {
                    // Resume at the next keyframe.
                    *next = next_keyframe(clip, second);
                    continue;
                }
                // Clips made of keyframes only follow the clock, so their flash meets the beep.
                let i = if clip.intra_only { second } else { *next };
                let i = i % clip.frames.len();
                *next = i + 1;
                let Some(mut w) = c.rtc.writer(s.mid) else { continue };
                let pt = w.payload_params().find(|p| p.spec().codec == str0m::format::Codec::H264);
                let Some(pt) = pt.map(|p| p.pt()) else { continue };
                if let Some(rid) = rid {
                    w = w.rid(*rid);
                }
                let time = MediaTime::from_90khz(self.video_ticks * (90_000 / FPS as u64));
                let _ = w.write(pt, now, time, clip.frames[i].clone());
                c.drain(&mut self.events, &mut sent);
            }
        }
        self.state.lock().sent_bytes += sent;
    }
}

fn next_keyframe(clip: &Clip, from: usize) -> usize {
    let n = clip.frames.len();
    (0..n).map(|i| (from + i) % n).find(|i| clip.is_keyframe(*i)).unwrap_or(0)
}
