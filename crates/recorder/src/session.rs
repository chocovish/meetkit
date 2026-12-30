//! One running recording: listens to the room, draws, mixes, and hands the result to the encoder.
//!
//! Everything is shown a fixed time after it was captured. That leaves time for late and resent
//! packets, and keeps picture and sound together whatever route they took.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use meetkit_core::tap::{RoomControl, TapDemand, TapEvent, TapPacket};
use meetkit_protocol::{
    Fit, Layout, RecordingFile, RecordingInfo, RecordingMode, RecordingOptions, RecordingStatus, TrackKind,
    now_ms, parse_color,
};
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::audio::{AAC_FRAME, AacEncoder, AudioTrack, Mixer, RATE};
use crate::canvas::{Overlay, Picture, Scaler, Yuv, rgb_to_yuv};
use crate::encode::Output;
use crate::layout::{Frame, Rect, place};
use crate::mp4::VIDEO_SCALE;
use crate::raw::{Feed, Input};
use crate::scene::{Scene, Shot};
use crate::text::Fonts;
use crate::video::VideoTrack;

pub(crate) const DELAY: Duration = Duration::from_millis(400);
/// At the start and after a pause, wait this long for cameras before showing avatars.
const WARM_UP: Duration = Duration::from_millis(1_500);
pub(crate) const KEYFRAME_RETRY: Duration = Duration::from_millis(500);
/// A still picture is repeated this often, because some players stall on longer gaps.
const REPEAT_SECS: u64 = 1;
/// How often copied video gets a keyframe. Players can only jump to those.
pub(crate) const COPIED_KEYFRAMES: Duration = Duration::from_secs(10);
/// Asks for the best that is published.
pub(crate) const BEST: (u32, u32) = (3_840, 2_160);
const REPORT: Duration = Duration::from_secs(10);

const TILE_COLOR: [u8; 3] = [0x20, 0x26, 0x2d];
const TALKING_COLOR: [u8; 3] = [0x37, 0xc2, 0x8a];
const EDGE_COLOR: [u8; 3] = [0x4a, 0x54, 0x60];

pub enum Command {
    Stop,
    Pause(bool),
    Layout(Layout),
    /// Throw the file away.
    Abort,
}

#[derive(Clone)]
pub struct Shared {
    pub info: Arc<Mutex<RecordingInfo>>,
    /// `None` when composing from a raw recording.
    pub control: Option<RoomControl>,
}

impl Shared {
    /// Change the public state and tell the room.
    pub fn update(&self, change: impl FnOnce(&mut RecordingInfo)) {
        let info = {
            let mut i = self.info.lock();
            change(&mut i);
            i.clone()
        };
        if let Some(c) = &self.control {
            c.recording_changed(info);
        }
    }

    /// The status of a job isn't that of the recording it is made from.
    fn follow(&self, status: RecordingStatus) {
        if self.control.is_some() {
            self.update(|i| i.status = status);
        }
    }

    /// Everything is stored, and the video is made from it later.
    pub fn queue(&self, raw: RecordingFile) {
        self.update(|i| {
            i.ended_at = Some(now_ms());
            i.duration_ms = raw.duration_ms;
            i.raw_file = Some(raw);
            i.status = RecordingStatus::Queued;
        });
        let i = self.info.lock();
        info!(id = i.id, seconds = i.duration_ms / 1_000, "recording ended, video to be made");
    }

    pub fn finish(&self, result: Result<Vec<RecordingFile>, String>) {
        self.update(|i| {
            i.ended_at.get_or_insert_with(now_ms);
            match result {
                Ok(files) => {
                    i.duration_ms = files.first().map_or(i.duration_ms, |f| f.duration_ms);
                    i.files = files;
                    i.status = RecordingStatus::Complete;
                }
                Err(e) => {
                    i.error = Some(e);
                    i.status = RecordingStatus::Failed;
                }
            }
        });
        let i = self.info.lock();
        let seconds = i.duration_ms / 1_000;
        let what = if self.control.is_some() { "recording ended" } else { "composing ended" };
        info!(id = i.id, status = ?i.status, seconds, error = i.error, "{what}");
    }

    pub fn set_demands(&self, demands: Vec<TapDemand>) {
        if let Some(c) = &self.control {
            c.set_demands(demands);
        }
    }

    pub fn request_keyframe(&self, track: u32) {
        if let Some(c) = &self.control {
            c.request_keyframe(track);
        }
    }
}

/// Converts between capture times and places on the output timeline.
#[derive(Clone, Copy)]
struct Timeline {
    /// When output sample 0 would have been captured. Moves forward after a pause.
    origin: Instant,
    fps: u64,
}

impl Timeline {
    fn picture_time(&self, n: u64) -> Instant {
        self.origin + Duration::from_nanos(n * 1_000_000_000 / self.fps)
    }
    fn sample_at(&self, t: Instant) -> i64 {
        let us = |d: Duration| d.as_micros() as i64 * RATE as i64 / 1_000_000;
        match t.checked_duration_since(self.origin) {
            Some(d) => us(d),
            None => -us(self.origin - t),
        }
    }
}

enum State {
    /// Waiting for the first pictures since this moment.
    WarmingUp(Instant),
    Running,
    Paused,
}

pub struct Session {
    options: RecordingOptions,
    feed: Feed,
    commands: Receiver<Command>,
    shared: Shared,
    fonts: Arc<Fonts>,

    state: State,
    time: Timeline,
    /// The next picture's number.
    next: u64,
    /// Media captured before this is ignored.
    from: Instant,
    /// Room events that are not yet due.
    later: VecDeque<(Instant, TapEvent)>,

    scene: Scene,
    videos: HashMap<u32, VideoTrack>,
    audios: HashMap<u32, AudioTrack>,
    kinds: HashMap<u32, TrackKind>,
    asked_for_keyframe: HashMap<u32, Instant>,
    demands: Vec<TapDemand>,
    mixer: Mixer,
    aac: AacEncoder,
    /// Output samples written.
    samples: i64,

    stage: Stage,
    last_sent: Option<u64>,
    skipped: u64,
    /// Copy the video of the one person who is shown.
    source_mode: bool,
    /// Found in the raw recording that is being rendered.
    pause_in_feed: Option<bool>,
    /// The copied track, once its first keyframe has come, and when the last one came.
    copying: Option<(u32, Instant)>,
}

impl Session {
    pub fn new(
        options: RecordingOptions,
        feed: Feed,
        commands: Receiver<Command>,
        shared: Shared,
        fonts: Arc<Fonts>,
        logo: Option<Overlay>,
        aac: AacEncoder,
    ) -> Self {
        let now = feed.now();
        Self {
            source_mode: options.mode == RecordingMode::Source,
            copying: None,
            pause_in_feed: None,
            scene: Scene::new(&options, now),
            stage: Stage::new(&options, logo),
            time: Timeline { origin: now, fps: options.fps as u64 },
            options,
            feed,
            commands,
            shared,
            fonts,
            state: State::WarmingUp(now),
            next: 0,
            from: now,
            later: VecDeque::new(),
            videos: HashMap::new(),
            audios: HashMap::new(),
            kinds: HashMap::new(),
            asked_for_keyframe: HashMap::new(),
            demands: vec![],
            mixer: Mixer::new(),
            aac,
            samples: 0,
            last_sent: None,
            skipped: 0,
        }
    }

    /// Runs until stopped. Returns once the encoder has everything.
    pub fn run(mut self, output: Output) {
        let result = self.record(&output).and_then(|()| self.last_sound(&output));
        self.shared.follow(RecordingStatus::Ending);
        let result = match result {
            Ok(()) => output.finish(self.next),
            // Viewers should see that the stream is over.
            Err(e) if self.feed.is_live() => output.finish(self.next).and(Err(e)),
            // It can be made again, so half a video is of no use.
            Err(e) => {
                drop(output);
                Err(e)
            }
        };
        if self.skipped > 0 {
            warn!(skipped = self.skipped, "the encoder could not keep up; some pictures were left out");
        }
        let duration = self.duration_ms();
        self.shared.info.lock().duration_ms = duration;
        self.shared.finish(result);
    }

    fn duration_ms(&self) -> u64 {
        self.next * 1_000 / self.time.fps
    }

    fn record(&mut self, output: &Output) -> Result<(), String> {
        let limit = match self.options.max_duration {
            0 => u64::MAX,
            s => s as u64 * self.time.fps,
        };
        let mut report = Instant::now() + REPORT;
        loop {
            let wake = match self.state {
                State::Running => self.time.picture_time(self.next) + DELAY,
                _ => self.feed.now() + Duration::from_millis(20),
            };
            let mut stop = self.listen(wake);
            stop |= self.obey(output)?;
            if stop {
                // Media up to this moment is still waiting for its turn.
                let end = self.feed.now();
                while matches!(self.state, State::Running)
                    && self.time.picture_time(self.next) < end
                    && self.next < limit
                {
                    self.step(output, true)?;
                }
                return Ok(());
            }
            match self.state {
                State::Running => {
                    // Skip pictures rather than fall behind. Sound is never skipped.
                    let late = self.feed.now().saturating_duration_since(wake).as_nanos() as u64;
                    let behind = late * self.time.fps / 1_000_000_000;
                    if behind > 1 {
                        self.skipped += behind;
                        self.next += behind;
                    }
                    self.step(output, false)?;
                    if self.next >= limit {
                        return Ok(());
                    }
                }
                State::WarmingUp(since) => self.warm_up(since),
                State::Paused => {}
            }
            if Instant::now() > report {
                report = Instant::now() + REPORT;
                let ms = self.duration_ms();
                self.shared.info.lock().duration_ms = ms;
            }
        }
    }

    /// Take in room events until `wake`. True once the room is gone.
    fn listen(&mut self, wake: Instant) -> bool {
        loop {
            match self.feed.next(wake) {
                Ok(Input::Event(TapEvent::Closed)) => return true,
                Ok(Input::Event(TapEvent::Media(p))) => self.on_media(p),
                Ok(Input::Pause(on)) => {
                    self.pause_in_feed = Some(on);
                    return false;
                }
                Ok(Input::Layout(l)) => self.scene.set_layout(l),
                Ok(Input::Event(e)) => {
                    if let TapEvent::TrackPublished { key, info, .. } = &e {
                        self.kinds.insert(*key, info.kind);
                    }
                    if matches!(self.state, State::Running) {
                        self.later.push_back((self.feed.now(), e));
                    } else {
                        self.apply(e);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => return true,
            }
        }
    }

    fn on_media(&mut self, p: TapPacket) {
        if matches!(self.state, State::Paused) || p.captured < self.from {
            return;
        }
        match self.kinds.get(&p.track) {
            Some(TrackKind::Audio) => {
                let Ok(track) = (match self.audios.entry(p.track) {
                    std::collections::hash_map::Entry::Occupied(e) => Ok(e.into_mut()),
                    std::collections::hash_map::Entry::Vacant(e) => AudioTrack::new().map(|t| e.insert(t)),
                }) else {
                    return;
                };
                track.push(p);
            }
            Some(TrackKind::Video) => self.videos.entry(p.track).or_default().push(p),
            None => {}
        }
    }

    /// Follow commands from the API. True means stop.
    fn obey(&mut self, output: &Output) -> Result<bool, String> {
        loop {
            let command = match self.pause_in_feed.take() {
                Some(on) => Ok(Command::Pause(on)),
                None => self.commands.try_recv(),
            };
            match command {
                Ok(Command::Stop) => return Ok(true),
                Ok(Command::Abort) => return Err("stopped".into()),
                Ok(Command::Layout(l)) => self.scene.set_layout(l),
                Ok(Command::Pause(true)) if !matches!(self.state, State::Paused) => {
                    let end = self.feed.now();
                    while matches!(self.state, State::Running) && self.time.picture_time(self.next) < end {
                        self.step(output, true)?;
                    }
                    self.state = State::Paused;
                    self.forget_media();
                    self.demand(vec![]);
                    self.shared.follow(RecordingStatus::Paused);
                }
                Ok(Command::Pause(false)) if matches!(self.state, State::Paused) => {
                    let now = self.feed.now();
                    self.from = now;
                    self.state = State::WarmingUp(now);
                    self.shared.follow(RecordingStatus::Active);
                }
                Ok(Command::Pause(_)) => {}
                // The handle is dropped when the server shuts down hard.
                Err(TryRecvError::Disconnected) => return Ok(true),
                Err(TryRecvError::Empty) => return Ok(false),
            }
        }
    }

    fn forget_media(&mut self) {
        for (_, e) in std::mem::take(&mut self.later) {
            self.apply(e);
        }
        self.videos.values_mut().for_each(VideoTrack::clear);
        self.audios.values_mut().for_each(AudioTrack::clear);
        self.stage.invalidate();
        self.copying = None;
    }

    fn apply(&mut self, e: TapEvent) {
        match &e {
            TapEvent::TrackUnpublished { key } => {
                self.videos.remove(key);
                self.audios.remove(key);
                self.kinds.remove(key);
            }
            TapEvent::TrackMuted { key, muted: true } => {
                if let Some(v) = self.videos.get_mut(key) {
                    v.clear();
                }
            }
            _ => {}
        }
        self.scene.apply(e);
    }

    /// Ask for pictures and start when they have come.
    fn warm_up(&mut self, since: Instant) {
        let now = self.feed.now();
        self.scene.advance(&self.stage.frame, now, |_| true);
        let shots = if self.options.audio_only { vec![] } else { self.scene.shots(&self.stage.frame) };
        self.demand(self.wanted(&shots, &[]));
        let missing = shots
            .iter()
            .filter_map(|s| s.track)
            .any(|t| !self.videos.get(&t).is_some_and(VideoTrack::is_promising));
        // Someone who has just joined may still be connecting.
        if (missing || (shots.is_empty() && !self.options.audio_only)) && now < since + WARM_UP {
            return;
        }
        let first = self.next == 0;
        self.time.origin = now - (self.time.picture_time(self.next) - self.time.origin);
        self.samples = self.samples.max(self.time.sample_at(now) / AAC_FRAME as i64 * AAC_FRAME as i64);
        self.state = State::Running;
        if first && self.shared.control.is_some() {
            self.shared.update(|i| {
                i.status = RecordingStatus::Active;
                i.started_at = now_ms();
            });
        }
    }

    fn wanted(&self, shots: &[Shot], upcoming: &[Shot]) -> Vec<TapDemand> {
        let mut out: Vec<TapDemand> =
            self.scene.audio_tracks().map(|track| TapDemand { track, size: Some((0, 0)) }).collect();
        for s in shots.iter().chain(upcoming) {
            let Some(track) = s.track else { continue };
            let (w, h) = if self.source_mode { BEST } else { (s.tile.rect.w, s.tile.rect.h) };
            match out.iter_mut().find(|d| d.track == track) {
                Some(TapDemand { size: Some(size), .. }) if size.0 < w => *size = (w, h),
                Some(_) => {}
                None => out.push(TapDemand { track, size: Some((w, h)) }),
            }
        }
        out
    }

    fn demand(&mut self, demands: Vec<TapDemand>) {
        if demands == self.demands {
            return;
        }
        let keep: HashSet<u32> = demands.iter().map(|d| d.track).collect();
        for (key, v) in &mut self.videos {
            // It will start with a new keyframe if it is needed again. A raw recording has nobody to
            // ask for one, but it has everyone's packets.
            if !keep.contains(key) && self.feed.is_live() {
                v.clear();
            }
        }
        self.demands = demands.clone();
        self.shared.set_demands(demands);
    }

    /// Produce one picture and the sound that goes with it.
    fn step(&mut self, output: &Output, finishing: bool) -> Result<(), String> {
        let t = self.time.picture_time(self.next);
        while self.later.front().is_some_and(|(at, _)| *at <= t) {
            let (_, e) = self.later.pop_front().expect("checked");
            self.apply(e);
        }
        self.sound(output)?;
        if self.options.audio_only {
            self.next += 1;
            self.demand(self.wanted(&[], &[]));
            return Ok(());
        }

        let videos = &self.videos;
        self.scene
            .advance(&self.stage.frame, t, |key| videos.get(&key).is_some_and(|v| v.picture().is_some()));
        let shots = self.scene.shots(&self.stage.frame);
        let upcoming = self.scene.upcoming(&self.stage.frame);
        self.demand(self.wanted(&shots, &upcoming));
        if self.source_mode && self.copy(shots.first().and_then(|s| s.track), t, output)? {
            self.next += 1;
            return Ok(());
        }

        let mut fresh = HashSet::new();
        // The nearest picture, not the latest one, or video would lag behind the sound by half a
        // frame on average.
        let nearest = t + Duration::from_nanos(500_000_000 / self.time.fps);
        for (key, v) in &mut self.videos {
            let p = v.advance(nearest);
            if p.new_picture {
                fresh.insert(*key);
            }
            if p.need_keyframe && self.demands.iter().any(|d| d.track == *key) {
                ask_for_keyframe(&mut self.asked_for_keyframe, &self.shared, *key, self.feed.now());
            }
        }
        let highlight = self.scene.highlighted().filter(|_| shots.len() > 1);
        self.stage.draw(shots, highlight, &fresh, &self.videos, &self.fonts);

        let n = self.next;
        self.next += 1;
        let due = self.last_sent.is_none_or(|l| n >= l + REPEAT_SECS * self.time.fps);
        if !self.stage.changed && !due {
            return Ok(());
        }
        if output.busy() {
            // When rendering there is no hurry.
            if !finishing && self.feed.is_live() {
                self.skipped += 1;
                return Ok(());
            }
            while output.busy() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let mut p = output.spare();
        self.stage.export(&mut p);
        self.last_sent = Some(n);
        output.picture(p, n)
    }

    /// Pass on original frames captured up to `t`. False if there is nothing to copy, and the
    /// person has to be drawn: their camera is off, or their browser doesn't send H.264.
    fn copy(&mut self, track: Option<u32>, t: Instant, output: &Output) -> Result<bool, String> {
        let video = track.and_then(|k| Some((k, self.videos.get_mut(&k)?)));
        let Some((key, video)) = video.filter(|(_, v)| v.is_h264()) else {
            if self.copying.take().is_some() {
                self.stage.changed = true;
            }
            return Ok(false);
        };
        while let Some(f) = video.take_encoded(t) {
            if self.copying.is_none_or(|(k, _)| k != key) && !f.key {
                continue;
            }
            if f.key {
                self.copying = Some((key, t));
            }
            let since = f.captured.saturating_duration_since(self.time.origin);
            let at = since.as_micros() as u64 * VIDEO_SCALE as u64 / 1_000_000;
            output.encoded(f.data, at, f.key)?;
        }
        let current = self.copying.filter(|(k, _)| *k == key);
        let stale = current.is_none_or(|(_, last)| t > last + COPIED_KEYFRAMES);
        if video.needs_keyframe() || stale {
            ask_for_keyframe(&mut self.asked_for_keyframe, &self.shared, key, self.feed.now());
        }
        // Until the first keyframe comes, whatever was shown before stays.
        Ok(current.is_some() || self.last_sent.is_some())
    }

    fn sound(&mut self, output: &Output) -> Result<(), String> {
        self.sound_until(self.time.sample_at(self.time.picture_time(self.next + 1)), output)
    }

    /// The encoder always holds some sound back, so push the end of the recording out of it.
    fn last_sound(&mut self, output: &Output) -> Result<(), String> {
        if self.next == 0 {
            return Ok(());
        }
        let end = self.next as i64 * RATE as i64 / self.time.fps as i64;
        self.sound_until(end + self.aac.delay as i64 + AAC_FRAME as i64 - 1, output)
    }

    fn sound_until(&mut self, until: i64, output: &Output) -> Result<(), String> {
        let time = self.time;
        let mut pcm = [0i16; AAC_FRAME * 2];
        while self.samples + AAC_FRAME as i64 <= until {
            self.samples += AAC_FRAME as i64;
            for a in self.audios.values_mut() {
                a.advance(self.samples, |t| time.sample_at(t), &mut self.mixer);
            }
            self.mixer.take(&mut pcm);
            if let Some(frame) = self.aac.encode(&pcm)? {
                output.audio(frame)?;
            }
        }
        Ok(())
    }
}

fn ask_for_keyframe(asked: &mut HashMap<u32, Instant>, shared: &Shared, key: u32, now: Instant) {
    if asked.get(&key).is_none_or(|last| now >= *last + KEYFRAME_RETRY) {
        asked.insert(key, now);
        shared.request_keyframe(key);
    }
}

/// The picture being composed. Only what changed is drawn again.
struct Stage {
    frame: Frame,
    canvas: Picture,
    background: Yuv,
    show_names: bool,
    logo: Option<(Overlay, u32, u32)>,
    shots: Vec<Shot>,
    highlight: Option<String>,
    /// Per shot.
    labels: Vec<Option<Rc<Overlay>>>,
    label_cache: HashMap<(String, u32, u32), Option<Rc<Overlay>>>,
    /// Source sizes when last drawn. A change means the bars around it move.
    sizes: Vec<Option<(u32, u32)>>,
    scaler: Scaler,
    changed: bool,
}

impl Stage {
    fn new(o: &RecordingOptions, logo: Option<Overlay>) -> Self {
        let background = rgb_to_yuv(parse_color(&o.background).unwrap_or_default());
        let (width, height) = if o.audio_only { (16, 16) } else { (o.width, o.height) };
        let margin = (height / 40) & !1;
        let logo = logo.map(|l| {
            let x = width.saturating_sub(l.width + margin) & !1;
            (l, x, margin)
        });
        Self {
            frame: Frame { width, height },
            canvas: Picture::new(width, height, background),
            background,
            show_names: o.show_names,
            logo,
            shots: vec![],
            highlight: None,
            labels: vec![],
            label_cache: HashMap::new(),
            sizes: vec![],
            scaler: Scaler::default(),
            changed: true,
        }
    }

    /// Draw everything again next time.
    fn invalidate(&mut self) {
        self.shots.clear();
    }

    /// Copy the finished picture out.
    fn export(&mut self, to: &mut Picture) {
        to.clone_from(&self.canvas);
        // On the copy, or a see-through logo would become more solid with every picture.
        if let Some((logo, x, y)) = &self.logo {
            to.blend(logo, *x, *y);
        }
        self.changed = false;
    }

    fn draw(
        &mut self,
        shots: Vec<Shot>,
        highlight: Option<&str>,
        fresh: &HashSet<u32>,
        videos: &HashMap<u32, VideoTrack>,
        fonts: &Fonts,
    ) {
        let geometry = |s: &[Shot]| s.iter().map(|s| (s.tile.rect, s.tile.fit)).collect::<Vec<(Rect, Fit)>>();
        let moved = geometry(&shots) != geometry(&self.shots);
        let mut dirty = vec![moved; shots.len()];
        if moved {
            let (w, h) = (self.frame.width, self.frame.height);
            self.canvas.fill(Rect::new(0, 0, w, h), self.background);
            self.sizes = vec![None; shots.len()];
            self.changed = true;
        }
        for (i, s) in shots.iter().enumerate() {
            let glows = |h: Option<&str>, s: &Shot| h == Some(s.identity.as_str()) && !s.tile.floating;
            let old = self.shots.get(i).filter(|_| !moved);
            let glow = glows(highlight, s);
            let glow_changed = old.map_or(glow, |o| glows(self.highlight.as_deref(), o) != glow);
            dirty[i] |= glow_changed || old != Some(s) || s.track.is_some_and(|t| fresh.contains(&t));
            if glow_changed {
                self.glow(s.tile.rect, glow);
            }
        }
        if self.shots != shots {
            self.labels = shots.iter().map(|s| self.label(s, fonts)).collect();
        }
        self.shots = shots;
        self.highlight = highlight.map(Into::into);
        for i in 0..self.shots.len() {
            // Whatever lies on top must be drawn again too.
            let covered = self.shots[..i]
                .iter()
                .zip(&dirty)
                .any(|(o, d)| *d && o.tile.rect.overlaps(&self.shots[i].tile.rect));
            dirty[i] |= covered;
            if dirty[i] {
                self.draw_tile(i, videos, fonts);
                self.changed = true;
            }
        }
    }

    fn radius(&self) -> u32 {
        self.frame.width.min(self.frame.height) / 90
    }

    /// A border around whoever talks, in the gap between tiles.
    fn glow(&mut self, r: Rect, on: bool) {
        let t = (self.radius() / 3).max(2) & !1;
        if r.x < t || r.y < t {
            return; // fills the frame
        }
        let outer = Rect::new(r.x - t, r.y - t, r.w + 2 * t, r.h + 2 * t);
        let color = if on { rgb_to_yuv(TALKING_COLOR) } else { self.background };
        self.canvas.fill(outer, color);
        self.canvas.round_corners(outer, self.radius() + t, self.background);
    }

    fn label(&mut self, s: &Shot, fonts: &Fonts) -> Option<Rc<Overlay>> {
        let r = s.tile.rect;
        if !self.show_names || r.w < 100 {
            return None;
        }
        let largest = self.frame.width.min(self.frame.height) / 34;
        let size = (r.h / 11).clamp(12, largest.max(12));
        let room = r.w - size;
        if self.label_cache.len() > 500 {
            self.label_cache.clear();
        }
        self.label_cache
            .entry((s.name.clone(), size, room))
            .or_insert_with(|| fonts.label(&s.name, size as f32, room as f32).map(Rc::new))
            .clone()
    }

    fn draw_tile(&mut self, i: usize, videos: &HashMap<u32, VideoTrack>, fonts: &Fonts) {
        let s = self.shots[i].clone();
        let r = s.tile.rect;
        let picture = s.track.and_then(|t| videos.get(&t)).and_then(VideoTrack::picture);
        match picture {
            Some(p) => {
                let (part, to) = place((p.width, p.height), r, s.tile.fit);
                let size = Some((p.width, p.height));
                if to != r && self.sizes[i] != size {
                    self.canvas.fill(r, rgb_to_yuv(TILE_COLOR));
                }
                self.sizes[i] = size;
                self.canvas.draw(p, part, to, &mut self.scaler);
            }
            None => {
                self.sizes[i] = None;
                self.canvas.fill(r, rgb_to_yuv(TILE_COLOR));
                let d = (r.w.min(r.h) * 2 / 5) & !1;
                let avatar = fonts.avatar(&s.identity, &s.name, d);
                self.canvas.blend(
                    &avatar,
                    r.x + (((r.w - avatar.width) / 2) & !1),
                    r.y + (((r.h - avatar.height) / 2) & !1),
                );
            }
        }
        if s.tile.floating {
            self.canvas.outline(r, 2, rgb_to_yuv(EDGE_COLOR));
        } else if r.w < self.frame.width {
            let glows = self.highlight.as_deref() == Some(&s.identity);
            let around = if glows { rgb_to_yuv(TALKING_COLOR) } else { self.background };
            self.canvas.round_corners(r, self.radius(), around);
        }
        if let Some(l) = self.labels[i].clone() {
            let margin = (l.height / 3) & !1;
            self.canvas.blend(&l, r.x + margin, r.y + r.h - l.height - margin);
        }
        debug!(tile = i, who = s.identity, "drawn");
    }
}
