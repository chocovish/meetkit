//! Encodes pictures and writes the file, on its own thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc;

use meetkit_protocol::{RecordingFile, RecordingOptions};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, QpRange,
    RateControlMode, SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;

use crate::audio::{AAC_FRAME, AacEncoder, RATE};
use crate::canvas::Picture;
use crate::hls::Hls;
use crate::mp4::{self, Format, Muxer, VIDEO_SCALE};
use crate::storage::Writer;

/// Pictures waiting to be encoded before new ones are skipped.
const MAX_WAITING: usize = 3;

/// Compresses pictures to H.264 with start codes.
pub trait VideoEncoder: Send {
    /// `key` asks for a keyframe, which must carry the parameter sets.
    fn encode(&mut self, p: &Picture, key: bool, out: &mut Vec<u8>) -> Result<(), String>;
}

struct OpenH264(Encoder);

impl OpenH264 {
    fn new(o: &RecordingOptions, threads: u16) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(o.effective_video_bitrate()))
            .max_frame_rate(FrameRate::from_hz(o.fps as f32))
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Medium)
            .profile(Profile::High)
            // Below 16 nobody sees the difference, but the file grows.
            .qp(QpRange::new(16, 45))
            // Keyframes are requested by time, since still pictures are skipped.
            .intra_frame_period(IntraFramePeriod::from_num_frames(0))
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .scene_change_detect(false)
            .skip_frames(false)
            .num_threads(threads)
            .vui(VuiConfig::bt601());
        Encoder::with_api_config(OpenH264API::from_source(), config)
            .map(Self)
            .map_err(|e| format!("H.264 encoder: {e}"))
    }
}

impl VideoEncoder for OpenH264 {
    fn encode(&mut self, p: &Picture, key: bool, out: &mut Vec<u8>) -> Result<(), String> {
        if key {
            self.0.force_intra_frame();
        }
        let (w, h) = (p.width as usize, p.height as usize);
        let source = YUVSlices::new((&p.y, &p.u, &p.v), (w, h), (w, w / 2, w / 2));
        let bits = self.0.encode(&source).map_err(|e| format!("H.264 encoder: {e}"))?;
        out.clear();
        bits.write_vec(out);
        Ok(())
    }
}

enum Job {
    /// With its number on the output timeline.
    Picture(Picture, u64),
    Audio(Vec<u8>),
    /// The length of the recording in pictures.
    Finish(u64),
}

/// The compositor's handle to the encoder thread.
pub struct Output {
    jobs: mpsc::Sender<Job>,
    waiting: Arc<AtomicUsize>,
    recycled: mpsc::Receiver<Picture>,
    result: mpsc::Receiver<Result<Vec<RecordingFile>, String>>,
}

pub struct Sinks {
    pub file: Option<Writer>,
    pub hls: Option<Arc<Hls>>,
}

impl Output {
    pub fn start(o: &RecordingOptions, aac: &AacEncoder, sinks: Sinks, threads: u16) -> Result<Self, String> {
        let video = if o.audio_only {
            None
        } else {
            Some(Box::new(OpenH264::new(o, threads)?) as Box<dyn VideoEncoder>)
        };
        let audio = Format::Aac {
            rate: RATE,
            config: aac.config.clone(),
            delay: aac.delay,
            bitrate: o.audio_bitrate,
        };
        let (jobs, rx) = mpsc::channel();
        let (recycle, recycled) = mpsc::channel();
        let (tx, result) = mpsc::channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let worker = Worker {
            video,
            audio,
            size: (o.width, o.height),
            tick: VIDEO_SCALE / o.fps,
            // Short enough to start watching a live stream quickly, longer when only a file is
            // made, because keyframes are large.
            interval: o.fps as u64 * if o.hls { 2 } else { 4 },
            sinks,
            mp4: None,
            held: None,
            last_key: 0,
            early_audio: vec![],
            waiting: waiting.clone(),
            recycle,
        };
        crate::background_thread("meetkit-encode", move || {
            let _ = tx.send(worker.run(rx));
        })?;
        Ok(Self { jobs, waiting, recycled, result })
    }

    /// True when a new picture would only pile up.
    pub fn busy(&self) -> bool {
        self.waiting.load(Relaxed) >= MAX_WAITING
    }

    /// An old picture whose memory can be used again.
    pub fn spare(&self) -> Picture {
        self.recycled.try_recv().unwrap_or_default()
    }

    pub fn picture(&self, p: Picture, number: u64) -> Result<(), String> {
        self.waiting.fetch_add(1, Relaxed);
        self.send(Job::Picture(p, number))
    }

    pub fn audio(&self, frame: Vec<u8>) -> Result<(), String> {
        self.send(Job::Audio(frame))
    }

    fn send(&self, job: Job) -> Result<(), String> {
        self.jobs.send(job).map_err(|_| match self.result.try_recv() {
            Ok(Err(e)) => e,
            _ => "the encoder stopped".into(),
        })
    }

    /// Blocks until the file is stored.
    pub fn finish(self, length: u64) -> Result<Vec<RecordingFile>, String> {
        self.send(Job::Finish(length))?;
        self.result.recv().unwrap_or(Err("the encoder stopped".into()))
    }
}

struct Worker {
    video: Option<Box<dyn VideoEncoder>>,
    audio: Format,
    size: (u32, u32),
    /// Length of one picture on the video track's clock.
    tick: u32,
    interval: u64,
    sinks: Sinks,
    /// Starts with the first keyframe, whose parameter sets go into the header.
    mp4: Option<Muxer>,
    /// The latest picture. Its length is only known when the next one comes.
    held: Option<(Vec<u8>, u64, bool)>,
    last_key: u64,
    early_audio: Vec<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    recycle: mpsc::Sender<Picture>,
}

impl Worker {
    fn run(mut self, jobs: mpsc::Receiver<Job>) -> Result<Vec<RecordingFile>, String> {
        let mut bits = vec![];
        while let Ok(job) = jobs.recv() {
            match job {
                Job::Picture(p, number) => {
                    let key = self.held.is_none() || number >= self.last_key + self.interval;
                    let encoder = self.video.as_mut().ok_or("no video in this recording")?;
                    let result = encoder.encode(&p, key, &mut bits);
                    let _ = self.recycle.send(p);
                    self.waiting.fetch_sub(1, Relaxed);
                    result?;
                    if bits.is_empty() {
                        continue; // the encoder skipped it
                    }
                    self.on_video(&bits, number, key)?;
                }
                Job::Audio(frame) => self.on_audio(frame)?,
                Job::Finish(length) => return self.finish(length),
            }
        }
        // The compositor died without finishing. Dropping the writer keeps what is stored.
        Err("the recorder stopped unexpectedly".into())
    }

    fn on_video(&mut self, bits: &[u8], number: u64, key: bool) -> Result<(), String> {
        self.close_held(number);
        if self.mp4.is_none() {
            let (sps, pps) = mp4::parameter_sets(bits).ok_or("the encoder sent no header")?;
            let (width, height) = self.size;
            self.begin(vec![Format::H264 { width, height, sps, pps }, self.audio.clone()])?;
        } else if key {
            self.cut(number - self.last_key)?;
        }
        if key {
            self.last_key = number;
        }
        self.held = Some((mp4::to_length_prefixed(bits), number, key));
        Ok(())
    }

    fn close_held(&mut self, next: u64) {
        if let (Some((data, number, key)), Some(mp4)) = (self.held.take(), &mut self.mp4) {
            mp4.push(0, &data, (next.saturating_sub(number).max(1)) as u32 * self.tick, key);
        }
    }

    fn on_audio(&mut self, frame: Vec<u8>) -> Result<(), String> {
        if self.mp4.is_none() {
            if self.video.is_some() {
                self.early_audio.push(frame);
                return Ok(());
            }
            self.begin(vec![self.audio.clone()])?;
        }
        let mp4 = self.mp4.as_mut().expect("begun above");
        let track = self.video.is_some() as usize;
        mp4.push(track, &frame, AAC_FRAME as u32, true);
        // Without video there are no keyframes to cut at.
        if self.video.is_none() && mp4.pending_bytes() > 128 << 10 {
            self.cut(0)?;
        }
        Ok(())
    }

    fn begin(&mut self, formats: Vec<Format>) -> Result<(), String> {
        let (mp4, head) = Muxer::new(formats);
        self.mp4 = Some(mp4);
        if let Some(hls) = &self.sinks.hls {
            hls.set_init([mp4::file_type(), head.clone()].concat());
        }
        if let Some(f) = &mut self.sinks.file {
            f.write(&head)?;
        }
        for frame in std::mem::take(&mut self.early_audio) {
            self.on_audio(frame)?;
        }
        Ok(())
    }

    fn cut(&mut self, pictures: u64) -> Result<(), String> {
        let Some(mp4) = &mut self.mp4 else { return Ok(()) };
        let data = mp4.cut();
        if data.is_empty() {
            return Ok(());
        }
        if let Some(f) = &mut self.sinks.file {
            f.write(&data)?;
        }
        if let Some(hls) = &self.sinks.hls {
            hls.push(data, pictures as f64 * self.tick as f64 / VIDEO_SCALE as f64);
        }
        Ok(())
    }

    fn finish(mut self, length: u64) -> Result<Vec<RecordingFile>, String> {
        self.close_held(length);
        self.cut(length.saturating_sub(self.last_key))?;
        if let Some(hls) = &self.sinks.hls {
            hls.end();
        }
        let Some(mp4) = &self.mp4 else { return Err("nothing was recorded".into()) };
        match self.sinks.file {
            Some(f) => f.finish(mp4).map(|f| vec![f]),
            None => Ok(vec![]),
        }
    }
}
