//! The public entry point.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use meetkit_protocol::*;
use parking_lot::RwLock;
use tokio::sync::{mpsc, oneshot};

use crate::FxHashMap;
use crate::net::{Net, NetConfig};
use crate::room::{JoinRequest, Room, RoomMsg, RoomShared};
use crate::shard::{self, ShardMsg, ShardSender};
use crate::tap::{Recorder, TapCommand};

/// Makes the list of STUN and TURN servers for one participant, given their identity. A function,
/// because TURN credentials should be short-lived and personal.
pub type IceServers = Arc<dyn Fn(&str) -> Vec<IceServer> + Send + Sync>;

#[derive(Clone)]
pub struct NodeConfig {
    pub net: NetConfig,
    /// Media worker threads. 0 picks one per CPU, up to 8.
    pub workers: usize,
    pub ice_servers: IceServers,
    /// Create rooms with default settings when someone joins one that doesn't exist.
    pub auto_create: bool,
    pub recorder: Option<Arc<dyn Recorder>>,
    /// Receives webhook events.
    pub events: Option<mpsc::UnboundedSender<WebhookEvent>>,
    /// How long someone may be gone before they count as having left.
    pub reconnect_grace: Duration,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            net: NetConfig::default(),
            workers: 0,
            ice_servers: Arc::new(|_| vec![]),
            auto_create: true,
            recorder: None,
            events: None,
            reconnect_grace: Duration::from_secs(20),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("could not open media ports: {0}")]
    Io(#[from] std::io::Error),
    #[error("room {0:?} already exists")]
    RoomExists(String),
    #[error("room {0:?} not found")]
    RoomNotFound(String),
    #[error("invalid room name")]
    InvalidName,
    #[error("{0}")]
    Rejected(String),
    #[error("room closed")]
    Closed,
}

/// How someone joins.
#[derive(Debug, Clone, Default)]
pub struct JoinOptions {
    /// Token from an earlier `joined` message, to take over that session.
    pub resume: Option<String>,
    /// Refuse to start a new session when `resume` doesn't match one. For login tokens that have
    /// expired since the meeting began.
    pub resume_only: bool,
    pub auto_subscribe: AutoSubscribe,
    pub delivery: Delivery,
}

/// Something to write to a participant's WebSocket.
#[derive(Debug, Clone)]
pub enum SignalOut {
    /// Shared, because broadcasts go to many people.
    Text(Arc<str>),
    /// Close the socket after sending what came before.
    Close,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeStats {
    pub rooms: usize,
    pub participants: usize,
    pub published_tracks: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub dropped_packets: u64,
}

struct Inner {
    config: NodeConfig,
    net: Arc<Net>,
    shards: Vec<ShardSender>,
    rooms: Arc<RwLock<FxHashMap<String, RoomRef>>>,
    next_room: AtomicU64,
    participants: Arc<AtomicUsize>,
    tracks: Arc<AtomicUsize>,
}

/// A media server. Cheap to clone.
#[derive(Clone)]
pub struct Node(Arc<Inner>);

/// Refers to a room on its worker thread.
#[derive(Clone)]
pub struct RoomRef {
    pub(crate) key: u64,
    shard: ShardSender,
}

/// One participant's signalling connection.
#[derive(Clone)]
pub struct Session {
    room: RoomRef,
    participant: u32,
    /// Tells a replaced WebSocket apart from the one that took over.
    connection: u32,
}

impl Node {
    /// Opens the media ports and starts the workers. Needs a Tokio runtime.
    pub async fn start(config: NodeConfig) -> Result<Self, NodeError> {
        // Timers are 15 ms late otherwise, too coarse to space packets well.
        #[cfg(windows)]
        // SAFETY: only changes how precise this process's timers are.
        unsafe {
            windows_sys::Win32::Media::timeBeginPeriod(1);
        }
        let net = Net::start(&config.net).await?;
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        let workers = if config.workers == 0 { cpus.clamp(1, 8) } else { config.workers };
        // One certificate for all connections. Making one per person costs time at every join.
        let cert = str0m::crypto::from_feature_flags()
            .dtls_provider
            .generate_certificate()
            .ok_or_else(|| std::io::Error::other("could not create a DTLS certificate"))?;
        let epoch = Instant::now();
        let next_peer = Arc::new(AtomicU64::new(1));
        let shards = (0..workers)
            .map(|i| shard::spawn(i, net.clone(), cert.clone(), epoch, next_peer.clone()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self(Arc::new(Inner {
            config,
            net,
            shards,
            rooms: Default::default(),
            next_room: AtomicU64::new(1),
            participants: Default::default(),
            tracks: Default::default(),
        })))
    }

    pub async fn create_room(&self, name: &str, config: RoomConfig) -> Result<RoomInfo, NodeError> {
        self.create(name, config)?.info().await
    }

    fn create(&self, name: &str, config: RoomConfig) -> Result<RoomRef, NodeError> {
        let ok = !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control);
        if !ok {
            return Err(NodeError::InvalidName);
        }
        if let Some(url) = &config.webhook_url {
            validate_webhook_url(url).map_err(NodeError::Rejected)?;
        }
        if let Some(auto) = &config.auto_record {
            auto.options.validate().map_err(NodeError::Rejected)?;
        }
        if let Some(hls) = &config.hls {
            let stream = RecordingOptions { hls: true, file: false, ..hls.clone() };
            stream.validate().map_err(NodeError::Rejected)?;
            if hls.file {
                RecordingOptions { hls: false, ..hls.clone() }.validate().map_err(NodeError::Rejected)?;
            }
        }
        if config.hls_after > 0 && config.hls.is_none() {
            return Err(NodeError::Rejected("hlsAfter needs hls".into()));
        }
        if config.codecs.is_empty() {
            return Err(NodeError::Rejected("codecs must not be empty".into()));
        }
        let inner = &self.0;
        let mut rooms = inner.rooms.write();
        if rooms.contains_key(name) {
            return Err(NodeError::RoomExists(name.into()));
        }
        let shard = inner.shards.iter().min_by_key(|s| s.rooms.load(Relaxed)).expect("a worker");
        shard.rooms.fetch_add(1, Relaxed);
        let key = inner.next_room.fetch_add(1, Relaxed);
        let room = RoomRef { key, shard: shard.clone() };
        let shared = RoomShared {
            this: room.clone(),
            registry: Arc::downgrade(&inner.rooms),
            ice_servers: inner.config.ice_servers.clone(),
            recorder: inner.config.recorder.clone(),
            events: inner.config.events.clone(),
            grace: inner.config.reconnect_grace,
            participants: inner.participants.clone(),
            tracks: inner.tracks.clone(),
        };
        let state = Room::new(name.to_owned(), config, shared);
        shard.send(ShardMsg::Create(key, Box::new(state)));
        rooms.insert(name.to_owned(), room.clone());
        Ok(room)
    }

    pub fn room(&self, name: &str) -> Result<RoomRef, NodeError> {
        let found = self.0.rooms.read().get(name).cloned();
        found.ok_or_else(|| NodeError::RoomNotFound(name.into()))
    }

    pub async fn rooms(&self) -> Vec<RoomInfo> {
        let refs: Vec<_> = self.0.rooms.read().values().cloned().collect();
        let mut out = Vec::with_capacity(refs.len());
        for r in refs {
            if let Ok(info) = r.info().await {
                out.push(info);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Add a participant. The caller has already verified the token behind `claims`. Messages for
    /// them, starting with `joined` or `waiting`, arrive on `signal`.
    pub async fn join(
        &self,
        room: &str,
        claims: Claims,
        options: JoinOptions,
        signal: mpsc::Sender<SignalOut>,
    ) -> Result<Session, DisconnectReason> {
        // A room may close between the lookup and the join, so try once more with a new one.
        for _ in 0..2 {
            let found = self.0.rooms.read().get(room).cloned();
            let target = match found {
                Some(r) => r,
                None if self.0.config.auto_create && !options.resume_only => {
                    match self.create(room, RoomConfig::default()) {
                        Ok(r) => r,
                        Err(NodeError::RoomExists(_)) => continue,
                        Err(_) => return Err(DisconnectReason::RoomEnded),
                    }
                }
                None => return Err(DisconnectReason::RoomEnded),
            };
            let (reply, rx) = oneshot::channel();
            target.send(RoomMsg::Join(Box::new(JoinRequest {
                claims: claims.clone(),
                options: options.clone(),
                signal: signal.clone(),
                reply,
            })));
            match rx.await {
                Ok(Ok((participant, connection))) => {
                    return Ok(Session { room: target, participant, connection });
                }
                Ok(Err(reason)) => return Err(reason),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        Err(DisconnectReason::RoomEnded)
    }

    pub fn stats(&self) -> NodeStats {
        let c = &self.0.net.counters;
        NodeStats {
            rooms: self.0.rooms.read().len(),
            participants: self.0.participants.load(Relaxed),
            published_tracks: self.0.tracks.load(Relaxed),
            bytes_in: c.bytes_in.load(Relaxed),
            bytes_out: c.bytes_out.load(Relaxed),
            dropped_packets: c.dropped.load(Relaxed),
        }
    }

    /// Replace the advertised TCP addresses, for hosts whose proxy address can change.
    pub fn set_tcp_advertise(&self, addrs: Vec<std::net::SocketAddr>) {
        self.0.net.set_tcp_advertise(addrs);
    }

    /// Tell everyone to reconnect elsewhere and finish recordings.
    pub async fn shutdown(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        for r in self.0.rooms.read().values() {
            r.send(RoomMsg::Shutdown);
        }
        // Rooms stay on their worker until their recordings are finished.
        while Instant::now() < deadline {
            if self.0.shards.iter().all(|s| s.rooms.load(Relaxed) == 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl RoomRef {
    pub(crate) fn send(&self, m: RoomMsg) {
        self.shard.send(ShardMsg::Room(self.key, m));
    }

    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> RoomMsg) -> Result<T, NodeError> {
        let (tx, rx) = oneshot::channel();
        self.send(make(tx));
        rx.await.map_err(|_| NodeError::Closed)
    }

    pub async fn info(&self) -> Result<RoomInfo, NodeError> {
        self.ask(RoomMsg::Info).await
    }

    pub async fn participants(&self) -> Result<Vec<ParticipantInfo>, NodeError> {
        self.ask(RoomMsg::Participants).await
    }

    pub async fn recordings(&self) -> Result<Vec<RecordingInfo>, NodeError> {
        self.ask(RoomMsg::Recordings).await
    }

    /// Returns the id of anything the action created.
    pub async fn moderate(&self, action: ModerationAction) -> Result<Option<String>, NodeError> {
        self.ask(|reply| RoomMsg::Moderate(Box::new(action), reply)).await?.map_err(NodeError::Rejected)
    }

    pub fn send_data(&self, topic: Option<String>, payload: String, to: Vec<String>) {
        self.send(RoomMsg::SendData { topic, payload, to });
    }

    pub(crate) fn tap(&self, id: String, cmd: TapCommand) {
        self.send(RoomMsg::Tap(id, cmd));
    }
}

impl Session {
    pub fn send(&self, envelope: ClientEnvelope) {
        self.room.send(RoomMsg::Client {
            participant: self.participant,
            connection: self.connection,
            envelope: Box::new(envelope),
        });
    }

    /// The WebSocket closed. The participant has a grace period to come back.
    pub fn signal_lost(&self) {
        self.room.send(RoomMsg::SignalLost { participant: self.participant, connection: self.connection });
    }
}
