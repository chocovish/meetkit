//! Raw recordings: everything a recorder would have received, to be rendered later.
//!
//! The file starts with a magic number. Entries follow, each with its length, kind and arrival
//! time in microseconds. A file that was cut off is usable up to there.

use std::collections::HashMap;
use std::io::{self, BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use meetkit_core::Codec;
use meetkit_core::tap::{TapDemand, TapEvent, TapPacket, TapReceiver};
use meetkit_protocol::{
    Layout, ParticipantInfo, RecordingFile, RecordingMode, RecordingOptions, RecordingStatus, Stage,
    TrackInfo, now_ms,
};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::scene::Scene;
use crate::session::{BEST, COPIED_KEYFRAMES, Command, DELAY, KEYFRAME_RETRY, Shared};
use crate::storage::Writer;
use crate::video::Reassembler;

const MAGIC: &[u8; 8] = b"MKRAW\0\0\x01";
const FLUSH_BYTES: usize = 256 << 10;
const FLUSH_TIME: Duration = Duration::from_secs(2);
/// Longer entries mean that the file is damaged.
const MAX_ENTRY: u32 = 4 << 20;

#[derive(Serialize, Deserialize)]
enum Note {
    Joined(ParticipantInfo),
    Updated(ParticipantInfo),
    Left(String),
    Published {
        identity: String,
        key: u32,
        info: TrackInfo,
    },
    Unpublished(u32),
    Muted {
        key: u32,
        muted: bool,
    },
    Speakers(Vec<(String, f32)>),
    Spotlight(Option<String>),
    Stage(Stage),
    Paused(bool),
    /// Someone chose another layout.
    Layout(Layout),
    /// The recording was ended on purpose.
    End,
}

/// Turns events into entries.
struct Log {
    start: Instant,
    buffer: Vec<u8>,
}

impl Log {
    fn new(start: Instant) -> Self {
        Self { start, buffer: MAGIC.to_vec() }
    }

    fn entry(&mut self, kind: u8, body: &[&[u8]]) {
        let at = self.start.elapsed().as_micros() as u64;
        let len: usize = body.iter().map(|b| b.len()).sum();
        self.buffer.extend((len as u32).to_le_bytes());
        self.buffer.push(kind);
        self.buffer.extend(at.to_le_bytes());
        body.iter().for_each(|b| self.buffer.extend_from_slice(b));
    }

    fn note(&mut self, n: &Note) {
        self.entry(0, &[&serde_json::to_vec(n).expect("notes serialise")]);
    }

    fn packet(&mut self, p: &TapPacket) {
        // Something captured shortly before the start has a negative time.
        let captured = match p.captured.checked_duration_since(self.start) {
            Some(d) => d.as_micros() as i64,
            None => -((self.start - p.captured).as_micros() as i64),
        };
        let codec = match p.codec {
            Codec::Opus => 0,
            Codec::H264 => 1,
            Codec::Vp8 => 2,
        };
        self.entry(
            1,
            &[
                &p.track.to_le_bytes(),
                &p.seq.to_le_bytes(),
                &p.timestamp.to_le_bytes(),
                &captured.to_le_bytes(),
                &[codec, p.layer, p.marker as u8],
                &p.payload,
            ],
        );
    }
}

/// Looks at the packets of one video like the composer will. Cameras only send a keyframe when they
/// are asked to, and later it is too late to ask.
struct Watch {
    packets: Reassembler,
    last_key: Instant,
    asked: Option<Instant>,
}

impl Watch {
    fn new(now: Instant) -> Self {
        Self { packets: Reassembler::default(), last_key: now, asked: None }
    }

    /// `regularly` is for video that is copied, since players can only jump to keyframes.
    fn needs_keyframe(&mut self, now: Instant, regularly: bool) -> bool {
        while let Some(f) = self.packets.pop(now - DELAY) {
            if f.key {
                self.last_key = now;
            }
        }
        let needed = self.packets.stuck() || (regularly && now > self.last_key + COPIED_KEYFRAMES);
        if !needed || self.asked.is_some_and(|t| now < t + KEYFRAME_RETRY) {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

/// The tracks that the composer can need, and how large.
fn wanted(o: &RecordingOptions, scene: &Scene) -> Vec<TapDemand> {
    let everything = o.mode == RecordingMode::Raw || o.keep_raw;
    let sound = scene.audio_tracks().map(|track| TapDemand { track, size: Some((0, 0)) });
    let video = scene.video_tracks().filter_map(|track| {
        // The best quality up to the size of the video, since it can't be had later.
        let size = if scene.is_fixed(track) { BEST } else { (o.width, o.height) };
        let used = !o.audio_only && (o.mode != RecordingMode::Source || scene.is_fixed(track));
        (everything || used).then_some(TapDemand { track, size: Some(size) })
    });
    sound.chain(video).collect()
}

/// Stores a room's packets as they come.
pub fn record(
    options: &RecordingOptions,
    events: TapReceiver,
    commands: Receiver<Command>,
    shared: Shared,
    mut writer: Writer,
) {
    let run = |writer: &mut Writer| -> Result<Duration, String> {
        let start = Instant::now();
        let mut log = Log::new(start);
        // Only used to know whose tracks are wanted.
        let mut scene = Scene::new(options, start);
        let mut demands = vec![];
        let mut videos: HashMap<u32, Watch> = HashMap::new();
        let mut looked = start;
        let mut flushed = start;
        let mut pause: Option<Instant> = None;
        let mut paused_for = Duration::ZERO;
        let limit = match options.max_duration {
            0 => Duration::MAX,
            s => Duration::from_secs(s as u64),
        };
        shared.update(|i| {
            i.status = RecordingStatus::Active;
            i.started_at = now_ms();
        });
        loop {
            let mut end = false;
            match events.recv_deadline(Instant::now() + Duration::from_millis(50)) {
                Ok(TapEvent::Media(p)) => {
                    if pause.is_none() {
                        log.packet(&p);
                        if p.codec != Codec::Opus {
                            videos.entry(p.track).or_insert_with(|| Watch::new(start)).packets.push(p);
                        }
                    }
                }
                Ok(TapEvent::Closed) | Err(RecvTimeoutError::Disconnected) => end = true,
                Ok(e) => {
                    if let Some(n) = to_note(&e, &options.exclude) {
                        log.note(&n);
                    }
                    if let TapEvent::TrackUnpublished { key } | TapEvent::TrackMuted { key, .. } = &e {
                        videos.remove(key);
                    }
                    scene.apply(e);
                    let now_wanted = wanted(options, &scene);
                    if now_wanted != demands {
                        shared.set_demands(now_wanted.clone());
                        demands = now_wanted;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            loop {
                match commands.try_recv() {
                    Ok(Command::Pause(on)) if on != pause.is_some() => {
                        log.note(&Note::Paused(on));
                        if let Some(since) = pause.take() {
                            paused_for += since.elapsed();
                        }
                        pause = on.then(Instant::now);
                        shared.update(|i| {
                            i.status = if on { RecordingStatus::Paused } else { RecordingStatus::Active }
                        });
                        if !on {
                            videos.clear();
                            scene.video_tracks().for_each(|t| shared.request_keyframe(t));
                        }
                    }
                    Ok(Command::Layout(l)) => log.note(&Note::Layout(l)),
                    Ok(Command::Stop) | Err(TryRecvError::Disconnected) => {
                        end = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                }
            }
            let now = Instant::now();
            if now > looked + Duration::from_millis(100) && pause.is_none() {
                looked = now;
                let copied = options.mode == RecordingMode::Source;
                for (track, video) in &mut videos {
                    if video.needs_keyframe(now, copied && scene.is_fixed(*track)) {
                        shared.request_keyframe(*track);
                    }
                }
            }
            let recorded =
                start.elapsed() - paused_for - pause.map_or(Duration::ZERO, |since| since.elapsed());
            end |= recorded >= limit;
            if end {
                log.note(&Note::End);
            }
            if end || log.buffer.len() > FLUSH_BYTES || flushed.elapsed() > FLUSH_TIME {
                writer.write(&log.buffer, recorded.as_millis() as u64)?;
                log.buffer.clear();
                flushed = Instant::now();
            }
            if end {
                return Ok(recorded);
            }
        }
    };
    let result = run(&mut writer).and_then(|recorded| {
        shared.update(|i| i.status = RecordingStatus::Ending);
        let duration_ms = recorded.as_millis() as u64;
        writer.finish_plain().map(|(path, size)| RecordingFile { path, size, duration_ms })
    });
    match result {
        Ok(file) if options.mode != RecordingMode::Raw => shared.queue(file),
        other => shared.finish(other.map(|f| vec![f])),
    }
}

fn to_note(e: &TapEvent, exclude: &[String]) -> Option<Note> {
    let hidden = |who: &String| exclude.contains(who);
    Some(match e {
        TapEvent::ParticipantJoined(p) if !hidden(&p.identity) => Note::Joined(p.clone()),
        TapEvent::ParticipantUpdated(p) if !hidden(&p.identity) => Note::Updated(p.clone()),
        TapEvent::ParticipantLeft { identity } if !hidden(identity) => Note::Left(identity.clone()),
        TapEvent::TrackPublished { identity, key, info } if !hidden(identity) => {
            Note::Published { identity: identity.clone(), key: *key, info: info.clone() }
        }
        TapEvent::TrackUnpublished { key } => Note::Unpublished(*key),
        TapEvent::TrackMuted { key, muted } => Note::Muted { key: *key, muted: *muted },
        TapEvent::Speakers(list) => {
            Note::Speakers(list.iter().filter(|(who, _)| !hidden(who)).cloned().collect())
        }
        TapEvent::Spotlight(who) => Note::Spotlight(who.clone().filter(|w| !hidden(w))),
        TapEvent::Stage(s) => Note::Stage(*s),
        _ => return None,
    })
}

/// Where a session gets its events and its sense of time from.
pub enum Feed {
    Live(TapReceiver),
    Replay(Box<Replay>),
}

/// Plays a raw recording back as fast as it is consumed. Time stands still in between.
pub struct Replay {
    input: BufReader<Box<dyn Read + Send>>,
    start: Instant,
    now: Instant,
    next: Option<(Instant, Item)>,
    /// Bytes used so far.
    used: Arc<AtomicU64>,
}

#[allow(clippy::large_enum_variant)] // one at a time
enum Item {
    Event(TapEvent),
    Pause(bool),
    Layout(Layout),
}

#[allow(clippy::large_enum_variant)] // one at a time
pub enum Input {
    Event(TapEvent),
    /// Someone paused or resumed the original recording here.
    Pause(bool),
    /// Someone chose another layout here.
    Layout(Layout),
}

impl Feed {
    /// `used` tells how far it has got.
    pub fn replay(input: Box<dyn Read + Send>, used: Arc<AtomicU64>) -> Result<Self, String> {
        let mut input = BufReader::with_capacity(1 << 20, input);
        let mut magic = [0; 8];
        input.read_exact(&mut magic).map_err(|e| format!("reading the raw recording: {e}"))?;
        if magic != *MAGIC {
            return Err("this is not a raw recording".into());
        }
        // Some way ahead, so that subtracting never leaves the range of the clock.
        let start = Instant::now() + Duration::from_secs(60);
        let mut r = Replay { input, start, now: start, next: None, used };
        r.next = r.read();
        Ok(Self::Replay(Box::new(r)))
    }

    pub fn now(&self) -> Instant {
        match self {
            Self::Live(_) => Instant::now(),
            Self::Replay(r) => r.now,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    /// The next event, or a timeout once `wake` has come.
    pub fn next(&mut self, wake: Instant) -> Result<Input, RecvTimeoutError> {
        let r = match self {
            Self::Live(tap) => return tap.recv_deadline(wake).map(Input::Event),
            Self::Replay(r) => r,
        };
        match &r.next {
            None => Err(RecvTimeoutError::Disconnected),
            Some((at, _)) if *at > wake => {
                r.now = r.now.max(wake);
                Err(RecvTimeoutError::Timeout)
            }
            Some(_) => {
                let (at, item) = r.next.take().expect("matched");
                r.now = r.now.max(at);
                r.next = r.read();
                Ok(match item {
                    Item::Event(e) => Input::Event(e),
                    Item::Pause(on) => Input::Pause(on),
                    Item::Layout(l) => Input::Layout(l),
                })
            }
        }
    }
}

impl Replay {
    /// `None` at the end, including a damaged one.
    fn read(&mut self) -> Option<(Instant, Item)> {
        loop {
            let mut head = [0; 13];
            self.input.read_exact(&mut head).ok()?;
            let len = u32::from_le_bytes(head[..4].try_into().expect("4 bytes"));
            let at = u64::from_le_bytes(head[5..].try_into().expect("8 bytes"));
            if len > MAX_ENTRY {
                info!("the raw recording is damaged after {} s", at / 1_000_000);
                return None;
            }
            let mut body = vec![0; len as usize];
            self.input.read_exact(&mut body).ok()?;
            self.used.fetch_add(head.len() as u64 + len as u64, Relaxed);
            let item = match head[4] {
                0 => match serde_json::from_slice(&body).ok()? {
                    Note::Joined(p) => TapEvent::ParticipantJoined(p),
                    Note::Updated(p) => TapEvent::ParticipantUpdated(p),
                    Note::Left(identity) => TapEvent::ParticipantLeft { identity },
                    Note::Published { identity, key, info } => {
                        TapEvent::TrackPublished { identity, key, info }
                    }
                    Note::Unpublished(key) => TapEvent::TrackUnpublished { key },
                    Note::Muted { key, muted } => TapEvent::TrackMuted { key, muted },
                    Note::Speakers(list) => TapEvent::Speakers(list),
                    Note::Spotlight(who) => TapEvent::Spotlight(who),
                    Note::Stage(s) => TapEvent::Stage(s),
                    Note::Paused(on) => {
                        return Some((self.start + Duration::from_micros(at), Item::Pause(on)));
                    }
                    Note::Layout(l) => {
                        return Some((self.start + Duration::from_micros(at), Item::Layout(l)));
                    }
                    Note::End => TapEvent::Closed,
                },
                1 => TapEvent::Media(self.packet(&body)?),
                // From a newer version.
                _ => continue,
            };
            return Some((self.start + Duration::from_micros(at), Item::Event(item)));
        }
    }

    fn packet(&self, b: &[u8]) -> Option<TapPacket> {
        let (head, payload) = b.split_at_checked(27)?;
        let captured = i64::from_le_bytes(head[16..24].try_into().ok()?);
        let distance = Duration::from_micros(captured.unsigned_abs());
        Some(TapPacket {
            track: u32::from_le_bytes(head[..4].try_into().ok()?),
            seq: u64::from_le_bytes(head[4..12].try_into().ok()?),
            timestamp: u32::from_le_bytes(head[12..16].try_into().ok()?),
            captured: if captured < 0 {
                self.start.checked_sub(distance)?
            } else {
                self.start.checked_add(distance)?
            },
            codec: match head[24] {
                0 => Codec::Opus,
                1 => Codec::H264,
                2 => Codec::Vp8,
                _ => return None,
            },
            layer: head[25],
            marker: head[26] == 1,
            payload: Arc::from(payload),
        })
    }
}

/// Reads an object piece by piece, so that a long recording doesn't have to fit in memory.
pub struct Pieces<F> {
    pub fetch: F,
    pub at: u64,
    pub piece: io::Cursor<Vec<u8>>,
}

impl<F: FnMut(u64) -> Result<Vec<u8>, String>> Read for Pieces<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.piece.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        let next = (self.fetch)(self.at).map_err(io::Error::other)?;
        self.at += next.len() as u64;
        self.piece = io::Cursor::new(next);
        self.piece.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_can_be_read_even_if_cut_off() {
        let start = Instant::now() - Duration::from_secs(5);
        let mut log = Log::new(start);
        let packet = TapPacket {
            track: 7,
            codec: Codec::H264,
            layer: 2,
            seq: 1 << 40,
            timestamp: 9,
            marker: true,
            payload: Arc::from(&[1u8, 2, 3][..]),
            captured: start - Duration::from_millis(30),
        };
        log.packet(&packet);
        log.note(&Note::Paused(true));
        log.note(&Note::Speakers(vec![("ann".into(), 0.5)]));
        log.note(&Note::Layout(Layout::Speaker));
        log.note(&Note::End);
        let all = log.buffer.clone();
        let read = |bytes: &[u8]| {
            let mut feed = Feed::replay(Box::new(io::Cursor::new(bytes.to_vec())), Arc::default()).unwrap();
            let started = feed.now();
            // Nothing before its time.
            let early = feed.next(started + Duration::from_secs(4));
            assert!(matches!(early, Err(RecvTimeoutError::Timeout)));
            assert_eq!(feed.now(), started + Duration::from_secs(4));
            let mut out = vec![];
            while let Ok(e) = feed.next(started + Duration::from_secs(60)) {
                out.push(e);
            }
            (started, out)
        };
        let (started, items) = read(&all);
        assert_eq!(items.len(), 5);
        let Input::Event(TapEvent::Media(p)) = &items[0] else { panic!() };
        assert_eq!((p.track, p.seq, p.layer, p.marker), (7, 1 << 40, 2, true));
        assert_eq!((&p.payload[..], p.captured), (&[1u8, 2, 3][..], started - Duration::from_millis(30)));
        assert!(matches!(items[1], Input::Pause(true)));
        assert!(matches!(items[3], Input::Layout(Layout::Speaker)));
        assert!(matches!(items[4], Input::Event(TapEvent::Closed)));
        assert_eq!(read(&all[..all.len() - 3]).1.len(), 4);
        assert!(Feed::replay(Box::new(&b"ftypisom"[..]), Arc::default()).is_err());
    }

    #[test]
    fn pieces_join_up() {
        let data: Vec<u8> = (0..=255).collect();
        let fetch = |at: u64| Ok(data[(at as usize).min(256)..(at as usize + 100).min(256)].to_vec());
        let mut out = vec![];
        Pieces { fetch, at: 0, piece: Default::default() }.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
    }
}
