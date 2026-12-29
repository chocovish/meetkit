//! Records MeetKit rooms to MP4 and HLS without a browser.
//!
//! The recorder sits in the server process and listens to rooms directly. It decodes only what is
//! shown, at about the size it is shown, and redraws only what changed.

mod audio;
mod canvas;
mod encode;
mod hls;
mod layout;
mod memory;
mod mp4;
mod raw;
mod scene;
mod session;
mod storage;
mod text;
mod video;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use base64::Engine;
use meetkit_core::tap::{Recorder, Tap};
use meetkit_protocol::{
    Layout, RecordingInfo, RecordingMode, RecordingOptions, RecordingStatus, StorageTarget, now_ms,
    validate_path,
};
use parking_lot::Mutex;
use tokio::runtime::Handle;

pub use hls::Hls;
pub use memory::return_freed_memory;
use raw::Feed;
use session::{Command, Session, Shared};
use text::Fonts;

#[derive(Clone)]
pub struct RecorderConfig {
    /// Used when a request doesn't name its own storage.
    pub storage: StorageTarget,
    /// Folder for local recordings.
    pub local_root: PathBuf,
    /// Folder with logos that requests may name.
    pub asset_dir: Option<PathBuf>,
    /// Fonts for names, besides those installed on the system.
    pub font_dir: Option<PathBuf>,
    /// Recordings at the same time. 0 means one per CPU core.
    pub max_recordings: usize,
    /// Threads per encoder. More than one only helps above 1080p30.
    pub encoder_threads: u16,
    /// Put in front of `/<id>/live.m3u8` in the address given to viewers.
    pub hls_base: String,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            storage: StorageTarget::Local,
            local_root: "recordings".into(),
            asset_dir: None,
            font_dir: None,
            max_recordings: 0,
            encoder_threads: 1,
            hls_base: "/hls".into(),
        }
    }
}

/// Viewers may still fetch the end of a stream for this long.
const HLS_LINGER: Duration = Duration::from_secs(60);

/// Give this to [`meetkit_core::NodeConfig`].
pub struct RecorderService {
    config: RecorderConfig,
    limit: usize,
    runtime: Handle,
    fonts: Arc<Fonts>,
    running: Arc<Mutex<HashMap<String, mpsc::Sender<Command>>>>,
    streams: Arc<Mutex<HashMap<String, Arc<Hls>>>>,
    /// Raw recordings being rendered.
    renders: Arc<Mutex<HashMap<String, Arc<Mutex<RecordingInfo>>>>>,
}

impl RecorderService {
    /// Must be called inside a Tokio runtime, which is then used for uploads.
    pub fn new(config: RecorderConfig) -> Result<Self, String> {
        // Find mistakes at the start rather than when the first meeting ends.
        storage::Storage::new(&config.storage, &config.local_root)?;
        meetkit_openh264::openh264()?;
        let cores = thread::available_parallelism().map_or(1, |n| n.get());
        let limit = if config.max_recordings == 0 { cores } else { config.max_recordings };
        let fonts = Arc::new(Fonts::load(config.font_dir.as_deref()));
        Ok(Self {
            config,
            limit,
            runtime: Handle::current(),
            fonts,
            running: Arc::default(),
            streams: Arc::default(),
            renders: Arc::default(),
        })
    }

    /// The live stream of a recording, if it has one.
    pub fn hls(&self, id: &str) -> Option<Arc<Hls>> {
        self.streams.lock().get(id).cloned()
    }

    /// Finish recordings that an earlier process left behind. Call it at the start and every
    /// minute or so, because another process's leftovers are only touched once they are old.
    pub async fn recover(&self) -> Vec<RecordingInfo> {
        match storage::Storage::new(&self.config.storage, &self.config.local_root) {
            Ok(s) => {
                let active = self.running.lock().keys().cloned().collect();
                s.recover(active).await
            }
            Err(_) => vec![],
        }
    }

    /// Make a video from the raw recording at `path`. Progress is available from
    /// [`Self::rendering`], and `done` gets the result.
    pub fn render(
        &self,
        id: String,
        room: String,
        path: &str,
        options: RecordingOptions,
        done: impl FnOnce(RecordingInfo) + Send + 'static,
    ) -> Result<RecordingInfo, String> {
        let target = options.storage.as_ref().unwrap_or(&self.config.storage);
        let storage = storage::Storage::new(target, &self.config.local_root)?;
        self.render_from(storage, id, room, path, options, done)
    }

    fn render_from(
        &self,
        storage: storage::Storage,
        id: String,
        room: String,
        path: &str,
        options: RecordingOptions,
        done: impl FnOnce(RecordingInfo) + Send + 'static,
    ) -> Result<RecordingInfo, String> {
        options.validate()?;
        validate_path(path)?;
        if options.mode == RecordingMode::Raw {
            return Err("choose live or source as the mode to render".into());
        }
        if options.hls {
            return Err("hls is only for live recordings".into());
        }
        let (from, runtime) = (path.to_owned(), self.runtime.clone());
        let open = move || Feed::replay(storage::open(&storage, &from, &runtime)?);
        let info = new_info(&id, &room, options.mode);
        let shared = Shared { info: Arc::new(Mutex::new(info)), control: None };
        let status = shared.info.clone();
        let renders = self.renders.clone();
        renders.lock().insert(id.clone(), status.clone());
        let finished = {
            let (renders, id) = (renders.clone(), id.clone());
            move || {
                let result = status.lock().clone();
                renders.lock().remove(&id);
                done(result);
            }
        };
        let started = self.launch(options, shared, None, open, finished);
        if started.is_err() {
            renders.lock().remove(&id);
        }
        started
    }

    /// How far rendering has come.
    pub fn rendering(&self, id: &str) -> Option<RecordingInfo> {
        Some(self.renders.lock().get(id)?.lock().clone())
    }

    /// Start a recording thread. `open` runs on it and says where the events come from.
    fn launch(
        &self,
        options: RecordingOptions,
        shared: Shared,
        hls: Option<Arc<Hls>>,
        open: impl FnOnce() -> Result<Feed, String> + Send + 'static,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<RecordingInfo, String> {
        let mut running = self.running.lock();
        if running.len() >= self.limit {
            return Err("this server is already making as many recordings as it can".into());
        }
        let info = shared.info.lock().clone();
        let id = info.id.clone();
        let file = if options.file {
            let target = options.storage.as_ref().unwrap_or(&self.config.storage);
            let storage = storage::Storage::new(target, &self.config.local_root)?;
            Some((storage, fill_path(&options, &info)?))
        } else {
            None
        };
        let layout = format!("{:?}", options.layout);
        let (commands, rx) = mpsc::channel();
        let job = Job {
            options,
            file,
            hls: hls.clone(),
            hls_base: self.config.hls_base.clone(),
            fonts: self.fonts.clone(),
            asset_dir: self.config.asset_dir.clone(),
            encoder_threads: self.config.encoder_threads,
            runtime: self.runtime.clone(),
        };
        let (all, streams, key) = (self.running.clone(), self.streams.clone(), id.clone());
        let runtime = self.runtime.clone();
        background_thread("meetkit-record", move || {
            job.run(open, rx, shared);
            all.lock().remove(&key);
            finished();
            runtime.spawn(async move {
                tokio::time::sleep(HLS_LINGER).await;
                streams.lock().remove(&key);
                memory::trim();
            });
        })?;
        running.insert(id.clone(), commands);
        if let Some(hls) = hls {
            self.streams.lock().insert(id.clone(), hls);
        }
        tracing::info!(id, room = info.room, mode = ?info.mode, layout, "recording started");
        Ok(info)
    }

    fn command(&self, id: &str, c: Command) -> Result<(), String> {
        let running = self.running.lock();
        let commands = running.get(id).ok_or("no such recording is running")?;
        commands.send(c).map_err(|_| "the recording has ended".into())
    }
}

/// Render a raw recording from one local file to another.
pub async fn render_file(from: &Path, to: &Path, options: RecordingOptions) -> Result<RecordingInfo, String> {
    let absolute = |p: &Path| std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()));
    let (from, to) = (absolute(from)?, absolute(to)?);
    let split = |p: &Path| Some((p.parent()?.to_owned(), p.file_name()?.to_str()?.to_owned()));
    let (from_dir, from_name) = split(&from).ok_or("name a file to read")?;
    let (to_dir, to_name) = split(&to).ok_or("name a file to write")?;
    let service = RecorderService::new(RecorderConfig {
        local_root: to_dir,
        encoder_threads: 4,
        ..Default::default()
    })?;
    let options = RecordingOptions { path: Some(to_name), storage: None, ..options };
    let source = storage::Storage::Local(from_dir);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let id = "render".to_owned();
    service.render_from(source, id, String::new(), &from_name, options, |i| drop(tx.send(i)))?;
    let info = rx.await.map_err(|_| "rendering stopped unexpectedly")?;
    match info.error {
        Some(e) => Err(e),
        None => Ok(info),
    }
}

impl Recorder for RecorderService {
    fn start(&self, tap: Tap, options: RecordingOptions) -> Result<RecordingInfo, String> {
        let hls = options
            .hls
            .then(|| Arc::new(Hls::new(options.effective_video_bitrate() + options.audio_bitrate)));
        let info = new_info(&tap.recording_id, &tap.room, options.mode);
        let shared = Shared { info: Arc::new(Mutex::new(info)), control: Some(tap.control.clone()) };
        self.launch(options, shared, hls, move || Ok(Feed::Live(tap.events)), || {})
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        self.command(id, Command::Stop)
    }
    fn pause(&self, id: &str, paused: bool) -> Result<(), String> {
        self.command(id, Command::Pause(paused))
    }
    fn set_layout(&self, id: &str, layout: Layout) -> Result<(), String> {
        self.command(id, Command::Layout(layout))
    }
}

/// Everything a recording thread needs. Preparing takes long enough to disturb a call, so it
/// happens there and not where the request came in.
struct Job {
    options: RecordingOptions,
    file: Option<(storage::Storage, String)>,
    hls: Option<Arc<Hls>>,
    hls_base: String,
    fonts: Arc<Fonts>,
    asset_dir: Option<PathBuf>,
    encoder_threads: u16,
    runtime: Handle,
}

impl Job {
    fn run(
        self,
        open: impl FnOnce() -> Result<Feed, String>,
        commands: mpsc::Receiver<Command>,
        shared: Shared,
    ) {
        if self.options.mode == RecordingMode::Raw {
            return match (open(), self.writer(vec![], &shared)) {
                (Ok(Feed::Live(events)), Ok(Some(writer))) => {
                    raw::record(&self.options, events, commands, shared, writer)
                }
                (Err(e), _) | (_, Err(e)) => shared.finish(Err(e)),
                _ => shared.finish(Err("raw recordings need a room and a file".into())),
            };
        }
        match open().and_then(|feed| Ok((feed, self.prepare(&shared)?))) {
            Ok((feed, (logo, aac, output))) => {
                Session::new(self.options, feed, commands, shared, self.fonts, logo, aac).run(output)
            }
            Err(e) => shared.finish(Err(e)),
        }
    }

    fn writer(&self, head: Vec<u8>, shared: &Shared) -> Result<Option<storage::Writer>, String> {
        let Some((storage, path)) = &self.file else { return Ok(None) };
        let (path, info) = (path.clone(), shared.info.clone());
        storage::Writer::create(storage, path, head, info, &self.runtime).map(Some)
    }

    #[allow(clippy::type_complexity)]
    fn prepare(
        &self,
        shared: &Shared,
    ) -> Result<(Option<canvas::Overlay>, audio::AacEncoder, encode::Output), String> {
        let logo = self.logo()?;
        let aac = audio::AacEncoder::new(self.options.audio_bitrate)?;
        let file = self.writer(mp4::reserved_head(), shared)?;
        let (shared, base) = (shared.clone(), self.hls_base.clone());
        let on_stream = move || {
            shared.update(|i| i.hls_url = Some(format!("{base}/{}/live.m3u8", i.id)));
        };
        let sinks = encode::Sinks { file, hls: self.hls.clone(), on_stream: Some(Box::new(on_stream)) };
        let output = encode::Output::start(&self.options, &aac, sinks, self.encoder_threads)?;
        Ok((logo, aac, output))
    }

    fn logo(&self) -> Result<Option<canvas::Overlay>, String> {
        let o = &self.options;
        let Some(logo) = &o.logo else { return Ok(None) };
        let bytes = match &self.asset_dir {
            Some(dir) if validate_path(logo).is_ok() && dir.join(logo).is_file() => {
                std::fs::read(dir.join(logo)).map_err(|e| format!("logo: {e}"))?
            }
            _ => {
                let data = logo.rsplit_once("base64,").map_or(logo.as_str(), |(_, d)| d);
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| "logo must be base64 or a file in the asset folder")?
            }
        };
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| format!("logo: {e}"))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4_096);
        limits.max_image_height = Some(4_096);
        limits.max_alloc = Some(128 << 20);
        reader.limits(limits);
        let image = reader.decode().map_err(|e| format!("logo: {e}"))?;
        // Resizing keeps the proportions.
        let small = image.resize(o.width / 5, o.height / 10, image::imageops::FilterType::Triangle);
        let rgba = small.to_rgba8();
        Ok(Some(canvas::Overlay::from_rgba(rgba.width(), rgba.height(), &rgba)))
    }
}

fn new_info(id: &str, room: &str, mode: RecordingMode) -> RecordingInfo {
    RecordingInfo {
        id: id.into(),
        room: room.into(),
        mode,
        status: RecordingStatus::Starting,
        started_at: now_ms(),
        ended_at: None,
        duration_ms: 0,
        files: vec![],
        hls_url: None,
        error: None,
    }
}

fn fill_path(o: &RecordingOptions, info: &RecordingInfo) -> Result<String, String> {
    let extension = match o.mode {
        RecordingMode::Raw => "mkraw",
        _ if o.audio_only => "m4a",
        _ => "mp4",
    };
    let default = format!("{{room}}/{{time}}-{{id}}.{extension}");
    // Room names may contain anything, paths may not.
    let room: String = info
        .room
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    let path = o
        .path
        .as_deref()
        .unwrap_or(&default)
        .replace("{room}", &room)
        .replace("{time}", &info.started_at.to_string())
        .replace("{id}", &info.id);
    validate_path(&path)?;
    Ok(path)
}

/// Recording must never slow down the call, so its threads step aside for others.
fn background_thread(name: &str, work: impl FnOnce() + Send + 'static) -> Result<(), String> {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            // Safe: affects only this thread, and failing just means normal priority.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
            work()
        })
        .map(drop)
        .map_err(|e| format!("starting a thread: {e}"))
}
