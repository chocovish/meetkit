//! A headless participant: joins a room, publishes synthetic media and decodes what it receives.

pub mod media;
mod rtc;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use meetkit_protocol::*;
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};

use media::{Clip, Tone};

/// Signalling, independent of how it is carried.
pub struct Signal {
    pub tx: mpsc::UnboundedSender<ClientEnvelope>,
    pub rx: mpsc::Receiver<String>,
}

impl Signal {
    /// Connect to a server's WebSocket.
    pub async fn connect(url: &str) -> Result<Self> {
        let (ws, _) = tokio_tungstenite::connect_async(url).await.context("connecting")?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut out) = mpsc::unbounded_channel::<ClientEnvelope>();
        let (incoming, rx) = mpsc::channel(1_000);
        tokio::spawn(async move {
            while let Some(m) = out.recv().await {
                let text = serde_json::to_string(&m).expect("serialises");
                if sink.send(text.into()).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        tokio::spawn(async move {
            while let Some(Ok(m)) = stream.next().await {
                if let Ok(text) = m.into_text()
                    && !text.is_empty()
                    && incoming.send(text.to_string()).await.is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { tx, rx })
    }
}

#[derive(Clone)]
pub enum Publish {
    /// Simulcast layers, smallest first.
    Video {
        source: TrackSource,
        layers: Vec<Arc<Clip>>,
    },
    Audio {
        source: TrackSource,
        tone: Tone,
    },
}

#[derive(Clone, Default)]
pub struct Options {
    /// Use ICE over TCP to this address instead of UDP.
    pub tcp: Option<SocketAddr>,
    /// Address to use UDP from. Defaults to loopback.
    pub bind: Option<IpAddr>,
    pub publish: Vec<Publish>,
    /// Decode received H.264 to learn its colour and size. Costs CPU.
    pub decode: bool,
}

/// What arrived for one remote track.
#[derive(Debug, Clone, Default)]
pub struct Received {
    pub frames: u64,
    pub bytes: u64,
    pub gaps: u64,
    pub last: Option<Instant>,
    /// Size and centre colour of the last decoded frame.
    pub picture: Option<(usize, usize, media::Colour)>,
    pub decode_errors: u64,
}

#[derive(Default)]
pub struct State {
    pub joined: Option<JoinedState>,
    pub messages: Vec<ServerMessage>,
    pub participants: HashMap<String, ParticipantInfo>,
    pub slots: Vec<SlotMapping>,
    pub received: HashMap<String, Received>,
    pub my_tracks: Vec<PublishedTrack>,
    pub publisher_connected: bool,
    pub subscriber_connected: bool,
    pub disconnected: Option<DisconnectReason>,
    pub offers: u32,
    pub sent_bytes: u64,
}

impl State {
    /// Received data for a participant's track.
    pub fn from(&self, identity: &str, source: TrackSource) -> Option<&Received> {
        let p = self.participants.get(identity)?;
        let t = p.tracks.iter().find(|t| t.source == source)?;
        self.received.get(&t.sid)
    }

    pub fn sid(&self, identity: &str, source: TrackSource) -> Option<String> {
        let p = self.participants.get(identity)?;
        p.tracks.iter().find(|t| t.source == source).map(|t| t.sid.clone())
    }

    pub fn count(&self, f: impl Fn(&ServerMessage) -> bool) -> usize {
        self.messages.iter().filter(|m| f(m)).count()
    }

    fn apply(&mut self, m: &ServerMessage) {
        match m {
            ServerMessage::Joined(j) => {
                self.participants = j.participants.iter().map(|p| (p.identity.clone(), p.clone())).collect();
                self.joined = Some((**j).clone());
            }
            ServerMessage::ParticipantJoined { participant }
            | ServerMessage::ParticipantUpdated { participant } => {
                self.participants.insert(participant.identity.clone(), participant.clone());
            }
            ServerMessage::ParticipantLeft { identity } => {
                self.participants.remove(identity);
            }
            ServerMessage::TrackPublished { identity, track } => {
                if let Some(p) = self.participants.get_mut(identity)
                    && !p.tracks.iter().any(|t| t.sid == track.sid)
                {
                    p.tracks.push(track.clone());
                }
            }
            ServerMessage::TrackUnpublished { identity, sid } => {
                if let Some(p) = self.participants.get_mut(identity) {
                    p.tracks.retain(|t| t.sid != *sid);
                }
            }
            ServerMessage::TrackMuted { identity, sid, muted } => {
                if let Some(p) = self.participants.get_mut(identity) {
                    for t in p.tracks.iter_mut().filter(|t| t.sid == *sid) {
                        t.muted = *muted;
                    }
                }
            }
            ServerMessage::Slots { slots } => self.slots = slots.clone(),
            ServerMessage::PublisherAnswer { tracks, .. } => self.my_tracks.extend(tracks.clone()),
            ServerMessage::Disconnected { reason, .. } => self.disconnected = Some(*reason),
            ServerMessage::SubscriberOffer { .. } => self.offers += 1,
            _ => {}
        }
    }
}

enum Command {
    Restart { fresh: bool },
    KeepLayers(usize),
    Stop,
}

/// A running participant. Dropping it disconnects without saying goodbye.
pub struct Bot {
    pub identity: String,
    state: Arc<Mutex<State>>,
    changed: watch::Receiver<()>,
    signal: mpsc::UnboundedSender<ClientEnvelope>,
    commands: mpsc::UnboundedSender<Command>,
    next_id: std::sync::atomic::AtomicU32,
}

impl Bot {
    /// Takes over a connection on which `join` has already been sent.
    pub fn start(identity: &str, signal: Signal, options: Options) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (notify, changed) = watch::channel(());
        let (commands, command_rx) = mpsc::unbounded_channel();
        let tx = signal.tx.clone();
        let runner = rtc::Runner::new(identity.to_owned(), signal, options, state.clone(), notify);
        tokio::spawn(runner.run(command_rx));
        Self { identity: identity.to_owned(), state, changed, signal: tx, commands, next_id: 1.into() }
    }

    pub fn send(&self, message: ClientMessage) {
        let _ = self.signal.send(ClientEnvelope { id: None, message });
    }

    /// Send and wait for the result.
    pub async fn request(&self, message: ClientMessage) -> Result<Option<String>> {
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.signal.send(ClientEnvelope { id: Some(id), message });
        let ack = self
            .wait("an acknowledgement", |s| {
                s.messages.iter().find_map(|m| match m {
                    ServerMessage::Ack { id: i, error, created } if *i == id => {
                        Some((error.clone(), created.clone()))
                    }
                    _ => None,
                })
            })
            .await?;
        match ack {
            (Some(e), _) => bail!("{e}"),
            (None, created) => Ok(created),
        }
    }

    pub async fn moderate(&self, action: ModerationAction) -> Result<Option<String>> {
        self.request(ClientMessage::Moderate { action }).await
    }

    pub fn state<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&self.state.lock())
    }

    /// Forget received media, to check what arrives from now on.
    pub fn reset_received(&self) {
        self.state.lock().received.clear();
    }

    pub async fn wait<T>(&self, what: &str, f: impl Fn(&State) -> Option<T>) -> Result<T> {
        self.wait_for(what, Duration::from_secs(10), f).await
    }

    pub async fn wait_for<T>(
        &self,
        what: &str,
        limit: Duration,
        f: impl Fn(&State) -> Option<T>,
    ) -> Result<T> {
        let mut changed = self.changed.clone();
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            changed.mark_unchanged();
            if let Some(v) = f(&self.state.lock()) {
                return Ok(v);
            }
            // An error means the bot has stopped, so nothing more will arrive.
            if !matches!(tokio::time::timeout_at(deadline, changed.changed()).await, Ok(Ok(()))) {
                let s = self.state.lock();
                bail!(
                    "{} waited {limit:?} for {what}. connected: pub {} sub {}, received: {:?}, slots: {:?}",
                    self.identity,
                    s.publisher_connected,
                    s.subscriber_connected,
                    s.received,
                    s.slots
                );
            }
        }
    }

    /// Rebuild the connections, as after a network change.
    pub fn restart(&self, fresh: bool) {
        let _ = self.commands.send(Command::Restart { fresh });
    }

    /// Send only the smallest `n` sizes of each video, as browsers do when short of bandwidth.
    pub fn keep_layers(&self, n: usize) {
        let _ = self.commands.send(Command::KeepLayers(n));
    }

    /// Vanish without a goodbye.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

impl Drop for Bot {
    fn drop(&mut self) {
        self.stop();
    }
}
