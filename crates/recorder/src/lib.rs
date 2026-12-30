//! Records MeetKit rooms to MP4 and HLS without a browser.
//!
//! While a meeting runs, the recorder only stores what people send. That costs next to nothing. The
//! MP4 is made from it afterwards, by this process or another one: see [`Job`]. Only live streams
//! are composed right away. Either way, only what is shown is drawn, and only what changed.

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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use base64::Engine;
use meetkit_core::tap::{Recorder, Tap, TapReceiver};
use meetkit_protocol::{
    Layout, RecordingFile, RecordingInfo, RecordingMode, RecordingOptions, RecordingStatus, RoomInfo,
    StorageTarget, now_ms, validate_path,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

pub use hls::Hls;
pub use memory::return_freed_memory;
use raw::Feed;
use session::{Command, Session, Shared};
use storage::Storage;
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
    /// Threads per encoder. More than one only helps above 1080p30.
    pub encoder_threads: u16,
    /// Put in front of `/<id>/live.m3u8` in the address given to viewers.
    pub hls_base: String,
    /// Videos are made on other machines, which can't read files that are stored locally.
    pub composed_elsewhere: bool,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            storage: StorageTarget::Local,
            local_root: "recordings".into(),
            asset_dir: None,
            font_dir: None,
            encoder_threads: 1,
            hls_base: "/hls".into(),
            composed_elsewhere: false,
        }
    }
}

/// Viewers may still fetch the end of a stream for this long.
const HLS_LINGER: Duration = Duration::from_secs(60);

/// A video to make from a raw recording.
///
/// Get it from [`RecorderService::take_job`] once a recording is queued, or from
/// [`RecorderService::job`], and give it to [`RecorderService::compose`].
#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub info: RecordingInfo,
    /// Path of the raw recording. It is in the same storage as the result.
    pub source: String,
    /// `path` has no placeholders any more.
    pub options: RecordingOptions,
    pub delete_source: bool,
    /// Where to send the result.
    #[serde(default)]
    pub webhooks: Vec<String>,
    /// As it was when the recording ended.
    #[serde(default)]
    pub room: Option<RoomInfo>,
    /// How often someone has begun with it.
    #[serde(default)]
    pub attempts: u32,
}

/// What an earlier process left behind.
#[derive(Default)]
pub struct Recovered {
    pub ended: Vec<RecordingInfo>,
    /// Some may have failed or be done already, but nobody was told.
    pub jobs: Vec<Job>,
}

struct Composing {
    /// How much of the raw recording has been used, and how large it is.
    read: Arc<AtomicU64>,
    size: Option<u64>,
    info: Arc<Mutex<RecordingInfo>>,
    commands: mpsc::Sender<Command>,
    aborted: Arc<AtomicBool>,
}

/// Give this to [`meetkit_core::NodeConfig`].
pub struct RecorderService {
    config: RecorderConfig,
    storage: Storage,
    runtime: Handle,
    fonts: Arc<Fonts>,
    /// Recordings of rooms.
    running: Arc<Mutex<HashMap<String, mpsc::Sender<Command>>>>,
    streams: Arc<Mutex<HashMap<String, Arc<Hls>>>>,
    composing: Mutex<HashMap<String, Composing>>,
    /// What to do once a recording has ended.
    planned: Arc<Mutex<HashMap<String, Job>>>,
    saved: Arc<Saved>,
    /// Held while finishing what was cut off, so that it is done only once.
    finishing: tokio::sync::Mutex<()>,
}

/// Why no video can be made from a recording.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderError {
    /// The options make no sense.
    Invalid(String),
    Missing(String),
    /// Someone may be working on it still.
    Busy(String),
    Storage(String),
}

/// Our jobs that have a file in the storage. Without one they wouldn't survive a restart.
struct Saved {
    jobs: Mutex<HashMap<String, Job>>,
    /// Held while writing, so that a slow write can't bring a deleted file back.
    writing: tokio::sync::Mutex<()>,
    storage: Storage,
    /// Tells our files from those of other processes.
    owner: String,
}

impl Saved {
    async fn put(&self, job: Job) {
        let id = job.info.id.clone();
        self.jobs.lock().insert(id.clone(), job);
        self.write(&id).await;
    }

    async fn remove(&self, id: &str) {
        let _writing = self.writing.lock().await;
        if self.jobs.lock().remove(id).is_some() {
            self.storage.delete_job(id).await;
        }
    }

    async fn write(&self, id: &str) {
        let _writing = self.writing.lock().await;
        let job = self.jobs.lock().get(id).cloned();
        if let Some(job) = job {
            self.storage.save_job(&job, &self.owner, now_ms()).await;
        }
    }
}

impl RecorderService {
    /// Must be called inside a Tokio runtime, which is then used for uploads.
    pub fn new(config: RecorderConfig) -> Result<Self, String> {
        // Find mistakes at the start rather than when the first meeting ends.
        let storage = Storage::new(&config.storage, &config.local_root)?;
        meetkit_openh264::openh264()?;
        let fonts = Arc::new(Fonts::load(config.font_dir.as_deref()));
        let saved = Saved {
            jobs: Mutex::default(),
            writing: Default::default(),
            storage: storage.clone(),
            owner: meetkit_core::new_id("OW"),
        };
        Ok(Self {
            config,
            storage,
            runtime: Handle::current(),
            fonts,
            running: Arc::default(),
            streams: Arc::default(),
            composing: Mutex::default(),
            planned: Arc::default(),
            saved: Arc::new(saved),
            finishing: Default::default(),
        })
    }

    /// The live stream of a recording, if it has one.
    pub fn hls(&self, id: &str) -> Option<Arc<Hls>> {
        self.streams.lock().get(id).cloned()
    }

    fn storage_for(&self, o: &RecordingOptions) -> Result<Storage, String> {
        match &o.storage {
            Some(target) => Storage::new(target, &self.config.local_root),
            None => Ok(self.storage.clone()),
        }
    }

    /// Put the logo itself into the options, since whoever draws it may not have the file. And find
    /// mistakes now, not after the call.
    fn take_logo(&self, o: &mut RecordingOptions) -> Result<(), String> {
        let Some(logo) = &mut o.logo else { return Ok(()) };
        if let Some(dir) = &self.config.asset_dir
            && validate_path(logo).is_ok()
            && dir.join(&*logo).is_file()
        {
            let bytes = std::fs::read(dir.join(&*logo)).map_err(|e| format!("logo: {e}"))?;
            *logo = base64::engine::general_purpose::STANDARD.encode(bytes);
        }
        let (width, height) = open_logo(logo)?.into_dimensions().map_err(|e| format!("logo: {e}"))?;
        if width > MAX_LOGO || height > MAX_LOGO {
            return Err(format!("logo: at most {MAX_LOGO} by {MAX_LOGO} pixels"));
        }
        Ok(())
    }

    // ---------------------------------------------------------------- jobs

    /// What is to be done with a recording whose status has become `queued`.
    pub fn take_job(&self, info: &RecordingInfo) -> Option<Job> {
        let job = self.planned.lock().remove(&info.id)?;
        Some(Job { info: info.clone(), ..job })
    }

    /// Make a video from the raw recording at `source`. It is left where it is.
    pub fn job(
        &self,
        id: String,
        room: String,
        source: &str,
        options: RecordingOptions,
    ) -> Result<Job, String> {
        let info = new_info(&id, &room, options.mode);
        self.job_for(info, source, options)
    }

    fn job_for(
        &self,
        mut info: RecordingInfo,
        source: &str,
        mut options: RecordingOptions,
    ) -> Result<Job, String> {
        options.validate()?;
        validate_path(source)?;
        if options.mode == RecordingMode::Raw {
            return Err("choose composed or source as the mode to render".into());
        }
        if options.hls {
            return Err("hls is only for rooms".into());
        }
        self.check_place(&options)?;
        self.storage_for(&options)?;
        self.take_logo(&mut options)?;
        info.mode = options.mode;
        info.status = RecordingStatus::Queued;
        let path = fill_path(options.path.as_deref(), default_path(&options), &info)?;
        if path == source {
            return Err("path and source are the same file".into());
        }
        options.path = Some(path);
        let webhooks = options.webhook_url.iter().cloned().collect();
        let source = source.to_owned();
        Ok(Job { info, source, options, delete_source: false, webhooks, room: None, attempts: 0 })
    }

    /// Like [`Self::job`], but `source` can also be a recording that was cut off, or its id. What
    /// was stored of it is completed first. The job then has that recording's id.
    pub async fn render(
        &self,
        id: String,
        room: String,
        source: &str,
        options: RecordingOptions,
    ) -> Result<Job, RenderError> {
        use RenderError::*;
        // Find mistakes before anything is changed.
        let job = self.job(id, room.clone(), source, options.clone()).map_err(Invalid)?;
        let storage = self.storage_for(&options).map_err(Invalid)?;
        let _finishing = self.finishing.lock().await;
        let Some(cut_off) = storage.find_cut_off(source).await.map_err(Storage)? else {
            return match storage.size(source).await.map_err(Storage)? {
                Some(_) => Ok(job),
                None => Err(Missing(format!("there is no raw recording {source} in this storage"))),
            };
        };
        let id = &cut_off.info.id;
        if self.running.lock().contains_key(id) || self.saved.jobs.lock().contains_key(id) {
            return Err(Busy("this recording is still being worked on".into()));
        }
        if !cut_off.wait.is_zero() {
            return Err(Busy(format!(
                "this recording may still be running on another server. Try again in {} seconds",
                cut_off.wait.as_secs() + 1
            )));
        }
        let mut info = cut_off.info.clone();
        if !room.is_empty() {
            info.room = room;
        }
        let mut job = self.job_for(info, &cut_off.path, options).map_err(Invalid)?;
        let done = storage.finish_cut_off(cut_off).await;
        let done = done.map_err(|e| if e == storage::NOTHING { Missing(e) } else { Storage(e) })?;
        tracing::info!(id = done.id, "completed a recording that was cut off");
        job.info = RecordingInfo { room: job.info.room, mode: job.info.mode, ..done };
        Ok(job)
    }

    /// Whether only this machine can read and write the job's files.
    pub fn is_local(&self, o: &RecordingOptions) -> bool {
        matches!(o.storage.as_ref().unwrap_or(&self.config.storage), StorageTarget::Local)
    }

    fn check_place(&self, o: &RecordingOptions) -> Result<(), String> {
        if self.config.composed_elsewhere && self.is_local(o) {
            return Err("videos are made on another server here, so recordings need S3 storage. \
                        Only mode raw can be stored locally"
                .into());
        }
        Ok(())
    }

    /// For a job that another machine will do: say where its files are.
    pub fn name_storage(&self, job: &mut Job) {
        job.options.storage.get_or_insert_with(|| self.config.storage.clone());
    }

    /// Do the job. `None` if [`Self::abort`] was called. Progress is available from
    /// [`Self::composing`].
    pub async fn compose(&self, job: &Job) -> Option<RecordingInfo> {
        match self.storage_for(&job.options) {
            Ok(s) => self.compose_from(s, job).await,
            Err(e) => Some(failed(job, e)),
        }
    }

    async fn compose_from(&self, source: Storage, job: &Job) -> Option<RecordingInfo> {
        let target = match self.storage_for(&job.options) {
            Ok(s) => s,
            Err(e) => return Some(failed(job, e)),
        };
        let path = job.options.path.clone().expect("filled in when the job was made");
        let id = job.info.id.clone();
        // Someone may have got halfway before.
        target.discard(&id, &path).await;
        let mut info = job.info.clone();
        info.status = RecordingStatus::Composing;
        info.duration_ms = 0;
        let shared = Shared { info: Arc::new(Mutex::new(info)), control: None };
        let (commands, rx) = mpsc::channel();
        let aborted = Arc::new(AtomicBool::new(false));
        let read = Arc::new(AtomicU64::new(0));
        let size = match &job.info.raw_file {
            Some(f) => Some(f.size),
            None => source.size(&job.source).await.ok().flatten(),
        };
        let (info, stop) = (shared.info.clone(), aborted.clone());
        let state = Composing { read: read.clone(), size, info, commands, aborted: stop };
        self.composing.lock().insert(id.clone(), state);

        let work = self.work(job.options.clone(), Some((target.clone(), path.clone())), None);
        let (from, runtime) = (job.source.clone(), self.runtime.clone());
        let open = move || Feed::replay(storage::open(&source, &from, &runtime)?, read);
        let (tx, done) = oneshot::channel();
        let theirs = shared.clone();
        tracing::info!(id, room = job.info.room, "composing started");
        let started = background_thread("meetkit-compose", move || {
            work.compose(open, rx, theirs);
            memory::trim();
            let _ = tx.send(());
        });
        if let Err(e) = started {
            shared.finish(Err(e));
        } else if done.await.is_err() {
            shared.finish(Err("the composer stopped unexpectedly".into()));
        }
        self.composing.lock().remove(&id);
        let mut info = shared.info.lock().clone();
        if info.status != RecordingStatus::Complete {
            target.discard(&id, &path).await;
            if aborted.load(Relaxed) {
                return None;
            }
        } else if job.delete_source {
            info.raw_file = None;
        }
        Some(info)
    }

    /// How far a job is that is being done here.
    pub fn composing(&self, id: &str) -> Option<RecordingInfo> {
        let all = self.composing.lock();
        let c = all.get(id)?;
        let done = c.read.load(Relaxed);
        // The last bit is to finish the file.
        let progress = c.size.filter(|s| *s > 0).map(|size| (done * 100 / size).min(99) as u32);
        Some(RecordingInfo { progress, ..c.info.lock().clone() })
    }

    /// Give up a job. What was made of it so far is thrown away.
    pub fn abort(&self, id: &str) {
        if let Some(c) = self.composing.lock().get(id) {
            c.aborted.store(true, Relaxed);
            let _ = c.commands.send(Command::Abort);
        }
    }

    /// Once the result is safe, what it was made from can go.
    pub async fn delete_source(&self, job: &Job) {
        if !job.delete_source {
            return;
        }
        let deleted = match self.storage_for(&job.options) {
            Ok(s) => s.delete(&job.source).await,
            Err(e) => Err(e),
        };
        if let Err(e) = deleted {
            tracing::warn!(id = job.info.id, "could not delete the raw recording: {e}");
        }
    }

    // ---------------------------------------------------------------- surviving restarts

    /// Remember a job in the storage. False if its files are in a storage of its own: its keys are
    /// never saved, so nobody could do the job later.
    pub async fn save_job(&self, job: &Job) -> bool {
        let saved = self.note_job(job);
        self.write_job(&job.info.id).await;
        saved
    }

    /// The first half of [`Self::save_job`], which takes no time.
    pub fn note_job(&self, job: &Job) -> bool {
        let can = job.options.storage.is_none();
        if can {
            self.saved.jobs.lock().insert(job.info.id.clone(), job.clone());
        }
        can
    }

    /// The other half. Does nothing if the job has been forgotten in the meantime.
    pub async fn write_job(&self, id: &str) {
        self.saved.write(id).await;
    }

    /// Someone else remembers it, or it is done.
    pub async fn forget_job(&self, id: &str) {
        self.saved.remove(id).await;
    }

    /// Call this all the time. It tells other processes that our jobs are taken care of.
    pub async fn keep_jobs(&self) {
        loop {
            tokio::time::sleep(self.storage.heartbeat()).await;
            let ids: Vec<String> = self.saved.jobs.lock().keys().cloned().collect();
            for id in ids {
                self.saved.write(&id).await;
            }
        }
    }

    /// Let the next process take over what is waiting here, at once.
    pub async fn release_jobs(&self) {
        let _writing = self.saved.writing.lock().await;
        let all: Vec<Job> = self.saved.jobs.lock().drain().map(|(_, job)| job).collect();
        for job in all.iter().filter(|j| j.info.status.is_over()) {
            self.storage.save_job(job, &self.saved.owner, 0).await;
        }
    }

    /// How often to call [`Self::recover`].
    pub fn recovery_interval(&self) -> Duration {
        self.storage.recovery_interval()
    }

    /// Finish what an earlier process left behind. Call it at the start and then regularly,
    /// because another process's leftovers are only touched once they are old.
    pub async fn recover(&self) -> Recovered {
        let _finishing = self.finishing.lock().await;
        let mut active: std::collections::HashSet<String> = self.running.lock().keys().cloned().collect();
        active.extend(self.composing.lock().keys().cloned());
        let mut out = Recovered::default();
        for info in self.storage.recover(active).await {
            match self.storage.load_job(&info.id).await {
                Some(mut job) if info.status == RecordingStatus::Complete => {
                    job.info = RecordingInfo {
                        status: RecordingStatus::Queued,
                        raw_file: info.files.first().cloned(),
                        files: vec![],
                        ..info
                    };
                    self.save_job(&job).await;
                    out.jobs.push(job);
                }
                Some(job) => {
                    let job = Job { info, ..job };
                    self.save_job(&job).await;
                    out.jobs.push(job);
                }
                None => out.ended.push(info),
            }
        }
        let mine = self.saved.jobs.lock().keys().cloned().collect();
        for mut job in self.storage.adopt_jobs(&mine, &self.saved.owner).await {
            if !job.info.status.is_over() {
                // Whoever recorded this died. Its file is usually found above.
                if self.storage.is_unfinished(&job.info.id, &job.source).await {
                    continue;
                }
                let Ok(size) = self.storage.size(&job.source).await else { continue };
                match size {
                    Some(size) => {
                        let duration_ms = job.info.duration_ms;
                        let raw = RecordingFile { path: job.source.clone(), size, duration_ms };
                        job.info.raw_file = Some(raw);
                        job.info.ended_at = Some(now_ms());
                    }
                    None => job.info = failed(&job, "interrupted before anything was stored".into()),
                }
            }
            if !job.info.status.is_finished() {
                job.info.status = RecordingStatus::Queued;
            }
            self.save_job(&job).await;
            out.jobs.push(job);
        }
        out
    }

    // ---------------------------------------------------------------- recording

    fn work(
        &self,
        options: RecordingOptions,
        file: Option<(Storage, String)>,
        hls: Option<Arc<Hls>>,
    ) -> Work {
        Work {
            options,
            file,
            hls,
            hls_base: self.config.hls_base.clone(),
            fonts: self.fonts.clone(),
            encoder_threads: self.config.encoder_threads,
            runtime: self.runtime.clone(),
        }
    }

    /// Run `record` on a thread of its own.
    fn launch(
        &self,
        info: &RecordingInfo,
        record: impl FnOnce(mpsc::Receiver<Command>) + Send + 'static,
    ) -> Result<(), String> {
        let (commands, rx) = mpsc::channel();
        let id = info.id.clone();
        self.running.lock().insert(id.clone(), commands);
        let (all, streams, key) = (self.running.clone(), self.streams.clone(), id.clone());
        let runtime = self.runtime.clone();
        let started = background_thread("meetkit-record", move || {
            record(rx);
            all.lock().remove(&key);
            runtime.spawn(async move {
                tokio::time::sleep(HLS_LINGER).await;
                streams.lock().remove(&key);
                memory::trim();
            });
        });
        if started.is_err() {
            self.running.lock().remove(&id);
        }
        started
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
    let mut job = service.job("render".into(), String::new(), "source", options)?;
    job.source = from_name;
    let info = service.compose_from(Storage::Local(from_dir), &job).await.ok_or("rendering was stopped")?;
    match info.error {
        Some(e) => Err(e),
        None => Ok(info),
    }
}

impl Recorder for RecorderService {
    fn start(&self, tap: Tap, mut options: RecordingOptions) -> Result<RecordingInfo, String> {
        let info = new_info(&tap.recording_id, &tap.room, options.mode);
        let id = info.id.clone();
        self.take_logo(&mut options)?;
        if options.hls {
            let bitrate = options.effective_video_bitrate() + options.audio_bitrate;
            let hls = Arc::new(Hls::new(bitrate));
            let shared = Shared { info: Arc::new(Mutex::new(info.clone())), control: Some(tap.control) };
            let work = self.work(options, None, Some(hls.clone()));
            self.launch(&info, move |rx| work.compose(move || Ok(Feed::Live(tap.events)), rx, shared))?;
            self.streams.lock().insert(id.clone(), hls);
            tracing::info!(id, room = info.room, "live stream started");
            return Ok(info);
        }

        let storage = self.storage_for(&options)?;
        let mut path = fill_path(options.path.as_deref(), default_path(&options), &info)?;
        let mut job = None;
        if options.mode != RecordingMode::Raw {
            self.check_place(&options)?;
            let source = fill_path(options.raw_path.as_deref(), DEFAULT_RAW_PATH, &info)?;
            if source == path {
                return Err("path and rawPath are the same file".into());
            }
            options.path = Some(std::mem::replace(&mut path, source.clone()));
            job = Some(Job {
                info: info.clone(),
                source,
                options: options.clone(),
                delete_source: !options.keep_raw,
                webhooks: tap.webhook_url.into_iter().collect(),
                room: None,
                attempts: 0,
            });
        }
        let layout = format!("{:?}", options.layout);
        let shared = Shared { info: Arc::new(Mutex::new(info.clone())), control: Some(tap.control) };
        let work = self.work(options, Some((storage, path)), None);
        if let Some(job) = &job {
            self.planned.lock().insert(id.clone(), job.clone());
        }
        // In case we don't live to see the end.
        let to_save = job.filter(|j| j.options.storage.is_none());
        let (planned, saved, key) = (self.planned.clone(), self.saved.clone(), id.clone());
        let started = self.launch(&info, move |rx| {
            let runtime = work.runtime.clone();
            if let Some(job) = to_save {
                let saved = saved.clone();
                runtime.spawn(async move { saved.put(job).await });
            }
            let result = shared.info.clone();
            work.record(tap.events, rx, shared);
            if result.lock().status != RecordingStatus::Queued {
                planned.lock().remove(&key);
                runtime.spawn(async move { saved.remove(&key).await });
            }
        });
        if let Err(e) = started {
            self.planned.lock().remove(&id);
            return Err(e);
        }
        tracing::info!(id, room = info.room, mode = ?info.mode, layout, "recording started");
        Ok(info)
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
struct Work {
    options: RecordingOptions,
    file: Option<(storage::Storage, String)>,
    hls: Option<Arc<Hls>>,
    hls_base: String,
    fonts: Arc<Fonts>,
    encoder_threads: u16,
    runtime: Handle,
}

impl Work {
    /// Store what people send.
    fn record(self, events: TapReceiver, commands: mpsc::Receiver<Command>, shared: Shared) {
        match self.writer(vec![], &shared) {
            Ok(Some(writer)) => raw::record(&self.options, events, commands, shared, writer),
            Ok(None) => shared.finish(Err("a recording needs a file".into())),
            Err(e) => shared.finish(Err(e)),
        }
    }

    /// Draw, mix and encode. `open` says where the events come from.
    fn compose(
        self,
        open: impl FnOnce() -> Result<Feed, String>,
        commands: mpsc::Receiver<Command>,
        shared: Shared,
    ) {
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
        let reader = open_logo(logo)?;
        let image = reader.decode().map_err(|e| format!("logo: {e}"))?;
        // Resizing keeps the proportions.
        let small = image.resize(o.width / 5, o.height / 10, image::imageops::FilterType::Triangle);
        let rgba = small.to_rgba8();
        Ok(Some(canvas::Overlay::from_rgba(rgba.width(), rgba.height(), &rgba)))
    }
}

/// MeetKit refuses larger logos.
const MAX_LOGO: u32 = 4_096;

fn open_logo(logo: &str) -> Result<image::ImageReader<std::io::Cursor<Vec<u8>>>, String> {
    let data = logo.rsplit_once("base64,").map_or(logo, |(_, d)| d);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| "logo must be base64 or a file in the asset folder")?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("logo: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_LOGO);
    limits.max_image_height = Some(MAX_LOGO);
    limits.max_alloc = Some(128 << 20);
    reader.limits(limits);
    Ok(reader)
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
        progress: None,
        raw_file: None,
        hls_url: None,
        error: None,
    }
}

const DEFAULT_RAW_PATH: &str = "raw/{room}/{time}-{id}.mkraw";

fn default_path(o: &RecordingOptions) -> &'static str {
    match o.mode {
        RecordingMode::Raw => "{room}/{time}-{id}.mkraw",
        _ if o.audio_only => "{room}/{time}-{id}.m4a",
        _ => "{room}/{time}-{id}.mp4",
    }
}

fn fill_path(path: Option<&str>, default: &str, info: &RecordingInfo) -> Result<String, String> {
    // Room names may contain anything, paths may not.
    let room: String = info
        .room
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    // When rendering, it may not be known.
    let room = if room.is_empty() { "unknown" } else { &room };
    let path = path
        .unwrap_or(default)
        .replace("{room}", room)
        .replace("{time}", &info.started_at.to_string())
        .replace("{id}", &info.id);
    validate_path(&path)?;
    Ok(path)
}

fn failed(job: &Job, error: String) -> RecordingInfo {
    let ended_at = Some(job.info.ended_at.unwrap_or_else(now_ms));
    RecordingInfo { status: RecordingStatus::Failed, error: Some(error), ended_at, ..job.info.clone() }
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
