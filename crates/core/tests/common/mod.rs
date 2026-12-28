//! A node on local ports, and bots connected to it without a WebSocket.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use meetkit_bot::media::{Clip, Colour, Tone};
use meetkit_bot::{Bot, Options, Publish, Signal};
use meetkit_core::{JoinOptions, NetConfig, Node, NodeConfig, SignalOut};
use meetkit_protocol::*;
use tokio::sync::mpsc;

pub struct Server {
    pub node: Node,
    pub tcp: SocketAddr,
    pub webhooks: mpsc::UnboundedReceiver<WebhookEvent>,
}

pub async fn server() -> Server {
    server_with(|_| {}).await
}

pub async fn server_with(change: impl FnOnce(&mut NodeConfig)) -> Server {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("LOG").unwrap_or("warn".into()))
        .with_test_writer()
        .try_init();
    // Reserve a port, since the bots need to know it up front.
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (events, webhooks) = mpsc::unbounded_channel();
    let mut config = NodeConfig {
        net: NetConfig {
            udp_bind: Some("127.0.0.1:0".parse().unwrap()),
            tcp_bind: Some(tcp),
            ..Default::default()
        },
        workers: 2,
        events: Some(events),
        reconnect_grace: Duration::from_secs(3),
        ..Default::default()
    };
    change(&mut config);
    Server { node: Node::start(config).await.unwrap(), tcp, webhooks }
}

#[derive(Default, Clone)]
pub struct Join {
    pub grants: Grants,
    pub resume: Option<String>,
    pub delivery: Delivery,
    pub options: Options,
}

impl Server {
    pub async fn join(&self, room: &str, identity: &str, publish: Vec<Publish>) -> Bot {
        let options = Options { publish, decode: true, ..Default::default() };
        self.join_as(room, identity, Join { options, ..Default::default() }).await.unwrap()
    }

    pub async fn join_role(&self, room: &str, identity: &str, role: Role, publish: Vec<Publish>) -> Bot {
        let options = Options { publish, decode: true, ..Default::default() };
        let grants = Grants { role: Some(role), room_record: true, ..Default::default() };
        self.join_as(room, identity, Join { options, grants, ..Default::default() }).await.unwrap()
    }

    pub async fn join_as(&self, room: &str, identity: &str, j: Join) -> Result<Bot, DisconnectReason> {
        let claims = Claims {
            sub: identity.into(),
            name: Some(identity.to_uppercase()),
            grants: j.grants,
            ..Default::default()
        };
        let (signal, mut from_node) = mpsc::channel(1_000);
        let how = JoinOptions { resume: j.resume, delivery: j.delivery, ..Default::default() };
        let session = self.node.join(room, claims, how, signal).await?;
        let (tx, mut to_node) = mpsc::unbounded_channel();
        let (texts, rx) = mpsc::channel(1_000);
        let closed = texts.clone();
        tokio::spawn(async move {
            while let Some(SignalOut::Text(t)) = from_node.recv().await {
                if texts.send(t.to_string()).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            // Like a socket, this ends when either side goes away.
            loop {
                tokio::select! {
                    m = to_node.recv() => match m {
                        Some(m) => session.send(m),
                        None => break,
                    },
                    () = closed.closed() => break,
                }
            }
            session.signal_lost();
        });
        Ok(Bot::start(identity, Signal { tx, rx }, j.options))
    }
}

/// Encoded once per test binary, since encoding is the slow part.
pub fn camera(colour: Colour) -> Publish {
    static CLIPS: OnceLock<Vec<(Colour, Vec<Arc<Clip>>)>> = OnceLock::new();
    let clips = CLIPS.get_or_init(|| {
        let sizes = [(320, 180), (640, 360), (1280, 720)];
        let clip = |c, (w, h)| Arc::new(Clip::colour(w, h, c, false, false));
        Colour::ALL.iter().map(|c| (*c, sizes.map(|s| clip(*c, s)).to_vec())).collect()
    });
    let layers = clips.iter().find(|(c, _)| *c == colour).unwrap().1.clone();
    Publish::Video { source: TrackSource::Camera, layers }
}

pub fn screen(colour: Colour) -> Publish {
    let Publish::Video { layers, .. } = camera(colour) else { unreachable!() };
    Publish::Video { source: TrackSource::ScreenShare, layers: vec![layers[2].clone()] }
}

pub fn mic() -> Publish {
    static TONE: OnceLock<Tone> = OnceLock::new();
    let tone = TONE.get_or_init(|| Tone::steady(440.0)).clone();
    Publish::Audio { source: TrackSource::Microphone, tone }
}

pub fn is_colour(got: Colour, want: Colour) -> bool {
    got.0.abs_diff(want.0) < 14 && got.1.abs_diff(want.1) < 14 && got.2.abs_diff(want.2) < 14
}

/// Wait until `bot` sees `identity`'s camera in `colour`, and return its size.
pub async fn sees(bot: &Bot, identity: &str, colour: Colour) -> (usize, usize) {
    bot.wait(&format!("{identity}'s camera"), |s| {
        let (w, h, c) = s.from(identity, TrackSource::Camera)?.picture?;
        is_colour(c, colour).then_some((w, h))
    })
    .await
    .unwrap()
}

pub async fn hears(bot: &Bot, identity: &str) {
    bot.wait(&format!("{identity}'s voice"), |s| {
        (s.from(identity, TrackSource::Microphone)?.frames > 20).then_some(())
    })
    .await
    .unwrap()
}

pub async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}
