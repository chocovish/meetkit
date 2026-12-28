//! Fills a room with synthetic people, to see what a server can take.
//!
//!     meetkit-load ws://localhost:7880 devkey secret --room demo --cameras 4 --viewers 20 --secs 60

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use meetkit_bot::media::{Clip, Colour, Tone};
use meetkit_bot::{Bot, Options, Publish, Signal};
use meetkit_protocol::*;

struct Args {
    url: String,
    key: String,
    secret: String,
    room: String,
    cameras: usize,
    viewers: usize,
    secs: u64,
    tcp: Option<String>,
}

fn args() -> Result<Args> {
    let mut plain = vec![];
    let mut a = Args {
        url: String::new(),
        key: String::new(),
        secret: String::new(),
        room: "load".into(),
        cameras: 4,
        viewers: 0,
        secs: 60,
        tcp: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        let mut value = || it.next().with_context(|| format!("{x} needs a value"));
        match x.as_str() {
            "--room" => a.room = value()?,
            "--cameras" => a.cameras = value()?.parse()?,
            "--viewers" => a.viewers = value()?.parse()?,
            "--secs" => a.secs = value()?.parse()?,
            "--tcp" => a.tcp = Some(value()?),
            _ if x.starts_with('-') => bail!("unknown option {x}"),
            _ => plain.push(x),
        }
    }
    let [url, key, secret] =
        plain.try_into().ok().context("usage: meetkit-load URL KEY SECRET [options]")?;
    (a.url, a.key, a.secret) = (url, key, secret);
    Ok(a)
}

async fn join(a: &Args, identity: String, options: Options) -> Result<Bot> {
    let claims = Claims {
        iss: a.key.clone(),
        sub: identity.clone(),
        exp: now_ms() / 1_000 + 3_600,
        grants: Grants { room: Some(a.room.clone()), room_join: true, ..Default::default() },
        ..Default::default()
    };
    let signal = Signal::connect(&format!("{}/rtc", a.url.trim_end_matches('/'))).await?;
    let bot = Bot::start(&identity, signal, options);
    bot.send(ClientMessage::Join {
        token: sign_token(&claims, &a.secret),
        protocol: PROTOCOL_VERSION,
        resume: None,
        auto_subscribe: AutoSubscribe::All,
        delivery: Default::default(),
    });
    bot.wait("joining", |s| s.joined.as_ref().map(|_| ())).await?;
    Ok(bot)
}

#[tokio::main]
async fn main() -> Result<()> {
    let a = args()?;
    println!("encoding the test video");
    let clips: Vec<Vec<Arc<Clip>>> = Colour::ALL
        .iter()
        .take(a.cameras)
        .map(|c| {
            [(320, 180), (640, 360), (1280, 720)]
                .map(|(w, h)| Arc::new(Clip::colour(w, h, *c, false, true)))
                .to_vec()
        })
        .collect();
    let tone = Tone::beeps(440.0);
    let tcp = match &a.tcp {
        Some(host) => tokio::net::lookup_host(host).await?.next(),
        None => None,
    };
    // Connecting a UDP socket sends nothing, but tells which of our addresses leads there.
    let host = a.url.split("://").last().unwrap_or_default().split('/').next().unwrap_or_default();
    let probe = std::net::UdpSocket::bind("0.0.0.0:0")?;
    probe.connect(host).with_context(|| format!("looking up {host}, which needs a port"))?;
    let bind = Some(probe.local_addr()?.ip());
    let mut bots = vec![];
    for n in 0..a.cameras + a.viewers {
        let mut publish = vec![];
        if n < a.cameras {
            let layers = clips[n % clips.len()].clone();
            publish.push(Publish::Video { source: TrackSource::Camera, layers });
            publish.push(Publish::Audio { source: TrackSource::Microphone, tone: tone.clone() });
        }
        let options = Options { publish, tcp, bind, decode: false };
        bots.push(join(&a, format!("load-{n}"), options).await?);
    }
    println!("{} people are in {:?}", bots.len(), a.room);
    tokio::time::sleep(Duration::from_secs(a.secs)).await;
    let (mut frames, mut gaps, mut bytes) = (0, 0, 0);
    for b in &bots {
        b.state(|s| {
            for r in s.received.values() {
                frames += r.frames;
                gaps += r.gaps;
                bytes += r.bytes;
            }
        });
    }
    println!("received {} MB in {frames} frames, {gaps} gaps", bytes >> 20);
    Ok(())
}
