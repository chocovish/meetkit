//! Where recordings go: a folder, or S3-compatible storage.
//!
//! Uploads happen while recording, in parts, so nothing big is kept in memory or on disk. A small
//! journal next to them lets another process finish the file if this one dies. Once a minute the
//! data that doesn't fill a part yet is stored too, so a crash costs a minute at most.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as sync_mpsc;
use std::time::{Duration, Instant};

use meetkit_protocol::{RecordingFile, RecordingInfo, RecordingStatus, StorageTarget, now_ms};
use parking_lot::Mutex;
use reqwest::{Method, StatusCode, header};
use rusty_s3::actions::{CreateMultipartUpload, ListObjectsV2, ListParts, S3Action};
use rusty_s3::{Bucket, Credentials, UrlStyle};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::mp4::{Muxer, RESERVED};
use crate::raw::Pieces;

/// R2 wants all parts but the last to be the same size. S3 wants at least 5 MiB.
const PART: usize = 8 << 20;
/// Parts waiting for a slow network before the encoder is held up.
const QUEUED_PARTS: usize = 4;
const SIGNED_FOR: Duration = Duration::from_secs(3_600);
const JOURNAL: &str = ".meetkit/active/";
const HEARTBEAT: Duration = Duration::from_secs(60);
/// A journal untouched for this long belongs to a process that is gone.
const ABANDONED_MS: u64 = 300_000;
/// After this, stop trying to finish a recording.
const HOPELESS_MS: u64 = 48 * 3_600_000;
/// The same for local files, which grow every few seconds.
const LOCAL_ABANDONED: Duration = Duration::from_secs(15);
const UNFINISHED: &str = "meetkit-part";

#[derive(Clone)]
pub enum Storage {
    Local(PathBuf),
    S3(Arc<S3>),
}

pub struct S3 {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

/// Written next to uploads in progress.
#[derive(Serialize, Deserialize)]
struct Journal {
    info: RecordingInfo,
    path: String,
    upload_id: String,
    /// Parts that come before the separately stored tail.
    tail_after: Option<usize>,
    alive_at: u64,
}

fn journal_path(id: &str) -> String {
    format!("{JOURNAL}{id}.json")
}
fn tail_path(id: &str) -> String {
    format!(".meetkit/tail/{id}")
}

impl Storage {
    pub fn new(target: &StorageTarget, local_root: &Path) -> Result<Self, String> {
        let StorageTarget::S3 { endpoint, bucket, region, access_key, secret_key, path_style } = target
        else {
            return Ok(Self::Local(local_root.to_owned()));
        };
        let url = endpoint.parse().map_err(|e| format!("storage endpoint: {e}"))?;
        let style = if *path_style { UrlStyle::Path } else { UrlStyle::VirtualHost };
        let bucket =
            Bucket::new(url, style, bucket.clone(), region.clone()).map_err(|e| format!("storage: {e}"))?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| e.to_string())?;
        let credentials = Credentials::new(access_key.clone(), secret_key.clone());
        Ok(Self::S3(Arc::new(S3 { bucket, credentials, http })))
    }

    /// Store something small in one go. Blocks.
    #[allow(dead_code)]
    pub fn put(&self, path: &str, data: Vec<u8>, kind: &'static str, rt: &Handle) -> Result<(), String> {
        match self {
            Self::Local(root) => {
                let target = root.join(path);
                create_parent(&target)?;
                fs::write(&target, data).map_err(|e| format!("writing {}: {e}", target.display()))
            }
            Self::S3(s3) => rt.block_on(s3.put(path, data, kind)),
        }
    }

    /// Read something small. Blocks.
    #[allow(dead_code)]
    pub fn get(&self, path: &str, rt: &Handle) -> Result<Vec<u8>, String> {
        match self {
            Self::Local(root) => fs::read(root.join(path)).map_err(|e| format!("reading {path}: {e}")),
            Self::S3(s3) => rt.block_on(s3.get(path)),
        }
    }

    /// Finish files that a crashed or killed process left behind. `active` are the recordings
    /// of this process.
    pub async fn recover(&self, active: HashSet<String>) -> Vec<RecordingInfo> {
        match self {
            Self::Local(root) => {
                let root = root.clone();
                let work = move || recover_folder(&root, &active, LOCAL_ABANDONED);
                tokio::task::spawn_blocking(work).await.unwrap_or_default()
            }
            Self::S3(s3) => s3.recover(&active, now_ms()).await,
        }
    }
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("mp4") => "video/mp4",
        Some("m4a") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn create_parent(target: &Path) -> Result<(), String> {
    let parent = target.parent().expect("paths have a parent");
    fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))
}

struct Response {
    etag: Option<String>,
    body: Vec<u8>,
}

impl S3 {
    async fn send<'a>(
        &self,
        method: Method,
        action: impl S3Action<'a>,
        body: Vec<u8>,
        kind: Option<&'static str>,
    ) -> Result<Response, String> {
        let headers = kind.map(|k| (header::CONTENT_TYPE, k.to_owned()));
        self.send_with(method, action, body, headers.as_slice()).await
    }

    async fn send_with<'a>(
        &self,
        method: Method,
        action: impl S3Action<'a>,
        body: Vec<u8>,
        headers: &[(header::HeaderName, String)],
    ) -> Result<Response, String> {
        let url = action.sign(SIGNED_FOR);
        let body = bytes::Bytes::from(body);
        let mut wait = 1;
        loop {
            let mut r = self.http.request(method.clone(), url.clone()).body(body.clone());
            for (name, value) in headers {
                r = r.header(name, value);
            }
            // Signed addresses are secrets, so keep them out of messages.
            let error = match r.send().await {
                Ok(r) if r.status().is_success() => {
                    let etag = r.headers().get(header::ETAG).and_then(|v| v.to_str().ok());
                    let etag = etag.map(str::to_owned);
                    match r.bytes().await {
                        Ok(b) => return Ok(Response { etag, body: b.to_vec() }),
                        Err(e) => e.without_url().to_string(),
                    }
                }
                Ok(r) => {
                    let status = r.status();
                    let text = r.text().await.unwrap_or_default();
                    let code = text.split("<Code>").nth(1).and_then(|t| t.split('<').next());
                    let e = format!("storage answered {status} {}", code.unwrap_or_default());
                    let temporary = status.is_server_error()
                        || matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT);
                    if !temporary {
                        return Err(e);
                    }
                    e
                }
                Err(e) => format!("storage can't be reached: {}", e.without_url()),
            };
            if wait > 32 {
                return Err(error);
            }
            warn!("{error}; trying again in {wait} s");
            tokio::time::sleep(Duration::from_secs(wait)).await;
            wait *= 2;
        }
    }

    async fn put(&self, path: &str, data: Vec<u8>, kind: &'static str) -> Result<(), String> {
        let mut action = self.bucket.put_object(Some(&self.credentials), path);
        action.headers_mut().insert("content-type", kind);
        self.send(Method::PUT, action, data, Some(kind)).await.map(drop)
    }

    async fn create_upload(&self, path: &str) -> Result<String, String> {
        let mut action = self.bucket.create_multipart_upload(Some(&self.credentials), path);
        let kind = content_type(path);
        action.headers_mut().insert("content-type", kind);
        let r = self.send(Method::POST, action, vec![], Some(kind)).await?;
        let xml = String::from_utf8_lossy(&r.body);
        let parsed = CreateMultipartUpload::parse_response(&xml).map_err(|e| e.to_string())?;
        Ok(parsed.upload_id().to_owned())
    }

    async fn upload_part(&self, path: &str, id: &str, number: u16, data: Vec<u8>) -> Result<String, String> {
        let action = self.bucket.upload_part(Some(&self.credentials), path, number, id);
        let r = self.send(Method::PUT, action, data, None).await?;
        r.etag.ok_or_else(|| "storage sent no ETag".into())
    }

    async fn complete(&self, path: &str, id: &str, etags: &[String]) -> Result<(), String> {
        let tags = etags.iter().map(String::as_str);
        let action = self.bucket.complete_multipart_upload(Some(&self.credentials), path, id, tags.clone());
        let body = self.bucket.complete_multipart_upload(Some(&self.credentials), path, id, tags).body();
        let r = self.send(Method::POST, action, body.into_bytes(), None).await?;
        // This one request can fail with status 200.
        let text = String::from_utf8_lossy(&r.body);
        if text.contains("<Error>") { Err("storage could not join the parts".into()) } else { Ok(()) }
    }

    async fn delete(&self, path: &str) -> Result<(), String> {
        let action = self.bucket.delete_object(Some(&self.credentials), path);
        self.send(Method::DELETE, action, vec![], None).await.map(drop)
    }

    async fn abort(&self, path: &str, id: &str) -> Result<(), String> {
        let action = self.bucket.abort_multipart_upload(Some(&self.credentials), path, id);
        self.send(Method::DELETE, action, vec![], None).await.map(drop)
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let action = self.bucket.get_object(Some(&self.credentials), path);
        self.send(Method::GET, action, vec![], None).await.map(|r| r.body)
    }

    /// Up to one part of an object from `at` on. Empty at the end.
    async fn piece(&self, path: &str, at: u64) -> Result<Vec<u8>, String> {
        let mut action = self.bucket.get_object(Some(&self.credentials), path);
        let range = format!("bytes={at}-{}", at + PART as u64 - 1);
        action.headers_mut().insert("range", range.clone());
        match self.send_with(Method::GET, action, vec![], &[(header::RANGE, range)]).await {
            Ok(r) => Ok(r.body),
            Err(e) if e.contains("416") => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    async fn recover(&self, active: &HashSet<String>, now: u64) -> Vec<RecordingInfo> {
        let mut out = vec![];
        let mut list = self.bucket.list_objects_v2(Some(&self.credentials));
        list.with_prefix(JOURNAL);
        let found = match self.send(Method::GET, list, vec![], None).await {
            Ok(r) => ListObjectsV2::parse_response(&String::from_utf8_lossy(&r.body))
                .map(|l| l.contents)
                .unwrap_or_default(),
            Err(e) => {
                warn!("can't look for unfinished recordings: {e}");
                return out;
            }
        };
        for entry in found {
            let Ok(body) = self.get(&entry.key).await else { continue };
            let Ok(j) = serde_json::from_slice::<Journal>(&body) else { continue };
            let age = now.saturating_sub(j.alive_at);
            if active.contains(&j.info.id) || age < ABANDONED_MS {
                continue;
            }
            let result = match self.finish_abandoned(&j).await {
                Err(e) if age < HOPELESS_MS => {
                    warn!(id = j.info.id, "could not finish a recording yet: {e}");
                    continue;
                }
                r => r,
            };
            let _ = self.delete(&tail_path(&j.info.id)).await;
            let _ = self.delete(&entry.key).await;
            out.push(recovered(j.info, &j.path, result));
        }
        out
    }

    async fn finish_abandoned(&self, j: &Journal) -> Result<u64, String> {
        let (mut etags, mut size, mut marker) = (vec![], 0, None);
        loop {
            let mut action = self.bucket.list_parts(Some(&self.credentials), &j.path, &j.upload_id);
            if let Some(m) = marker {
                action.set_part_number_marker(m);
            }
            let r = self.send(Method::GET, action, vec![], None).await?;
            let page =
                ListParts::parse_response(&String::from_utf8_lossy(&r.body)).map_err(|e| e.to_string())?;
            for p in &page.parts {
                // Parts upload in order, but stop at a gap to be sure.
                if p.number as usize == etags.len() + 1 {
                    etags.push(p.etag.clone());
                    size += p.size;
                }
            }
            marker = page.next_part_number_marker.filter(|_| !page.parts.is_empty());
            if marker.is_none() {
                break;
            }
        }
        // Only the last part may be small, so the tail fits if nothing came after it.
        if j.tail_after == Some(etags.len()) {
            let tail = self.get(&tail_path(&j.info.id)).await?;
            size += tail.len() as u64;
            etags.push(self.upload_part(&j.path, &j.upload_id, etags.len() as u16 + 1, tail).await?);
        }
        if etags.is_empty() {
            return Err("nothing had been uploaded yet".into());
        }
        self.complete(&j.path, &j.upload_id, &etags).await?;
        Ok(size)
    }
}

fn recovered(mut info: RecordingInfo, path: &str, result: Result<u64, String>) -> RecordingInfo {
    info.ended_at = Some(now_ms());
    match result {
        Ok(size) => {
            info!(id = info.id, path, "recovered an interrupted recording");
            info.status = RecordingStatus::Complete;
            info.files = vec![RecordingFile { path: path.into(), size, duration_ms: info.duration_ms }];
            info.error = Some("interrupted: up to a minute at the end may be missing".into());
        }
        Err(e) => {
            warn!(id = info.id, path, "could not recover a recording: {e}");
            info.status = RecordingStatus::Failed;
            info.error = Some(format!("interrupted: {e}"));
        }
    }
    info
}

fn recover_folder(root: &Path, active: &HashSet<String>, quiet: Duration) -> Vec<RecordingInfo> {
    let mut out = vec![];
    let mut folders = vec![root.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
                continue;
            }
            if path.extension().is_none_or(|e| e != UNFINISHED) {
                continue;
            }
            // The journal is beside it, with one more extension.
            let journal = path.with_added_extension("json");
            let Ok(info) = fs::read(&journal)
                .map_err(drop)
                .and_then(|b| serde_json::from_slice::<RecordingInfo>(&b).map_err(drop))
            else {
                continue;
            };
            let modified = fs::metadata(&path).and_then(|m| m.modified());
            let recent = modified.is_ok_and(|t| t.elapsed().is_ok_and(|e| e < quiet));
            if active.contains(&info.id) || recent {
                continue;
            }
            let done = path.with_extension("");
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let result = fs::rename(&path, &done).map(|_| size).map_err(|e| e.to_string());
            let _ = fs::remove_file(&journal);
            let name = done.strip_prefix(root).unwrap_or(&done).to_string_lossy().replace('\\', "/");
            out.push(recovered(info, &name, result));
        }
    }
    out
}

/// Opens a stored file for reading from start to end.
pub fn open(storage: &Storage, path: &str, rt: &Handle) -> Result<Box<dyn Read + Send>, String> {
    match storage {
        Storage::Local(root) => {
            let f = File::open(root.join(path)).map_err(|e| format!("opening {path}: {e}"))?;
            Ok(Box::new(f))
        }
        Storage::S3(s3) => {
            let (s3, path, rt) = (s3.clone(), path.to_owned(), rt.clone());
            let fetch = move |at: u64| rt.block_on(s3.piece(&path, at));
            Ok(Box::new(Pieces { fetch, at: 0, piece: Default::default() }))
        }
    }
}

/// A file being recorded.
pub struct Writer {
    path: String,
    info: Arc<Mutex<RecordingInfo>>,
    target: Target,
    /// The first part stays here, since its beginning is replaced at the end.
    first: Vec<u8>,
    /// The first part has been written out.
    started: bool,
    buffer: Vec<u8>,
    tail_stored: Instant,
    written: u64,
}

enum Target {
    Local { file: Option<File>, root: PathBuf },
    S3(Upload),
}

impl Writer {
    /// `head` is what an MP4 starts with until it is finished. Other files have none.
    pub fn create(
        storage: &Storage,
        path: String,
        head: Vec<u8>,
        info: Arc<Mutex<RecordingInfo>>,
        rt: &Handle,
    ) -> Result<Self, String> {
        let target = match storage {
            Storage::Local(root) => {
                let part = part_path(root, &path);
                create_parent(&part)?;
                let file = File::create(&part).map_err(|e| format!("creating {}: {e}", part.display()))?;
                write_journal(&part, &info)?;
                Target::Local { file: Some(file), root: root.clone() }
            }
            Storage::S3(s3) => Target::S3(Upload::start(s3.clone(), path.clone(), info.clone(), rt)),
        };
        Ok(Self {
            path,
            info,
            target,
            first: head,
            started: false,
            buffer: vec![],
            tail_stored: Instant::now(),
            written: 0,
        })
    }

    /// `length_ms` is how long the recording is with this, in case the server dies.
    pub fn write(&mut self, data: &[u8], length_ms: u64) -> Result<(), String> {
        self.written += data.len() as u64;
        self.info.lock().duration_ms = length_ms;
        if let Target::Local { file, root } = &mut self.target {
            let file = file.as_mut().expect("open while recording");
            if !std::mem::replace(&mut self.started, true) {
                file.write_all(&std::mem::take(&mut self.first)).map_err(|e| e.to_string())?;
            }
            file.write_all(data).map_err(|e| format!("writing the recording: {e}"))?;
            return write_journal(&part_path(root, &self.path), &self.info);
        }
        self.buffer.extend_from_slice(data);
        self.ship()?;
        if self.tail_stored.elapsed() > HEARTBEAT {
            self.store_tail();
        }
        Ok(())
    }

    fn store_tail(&mut self) {
        self.tail_stored = Instant::now();
        let head = if self.started { &[][..] } else { &self.first };
        if let Target::S3(upload) = &mut self.target {
            upload.tail([head, &self.buffer].concat());
        }
    }

    /// Send every full part.
    fn ship(&mut self) -> Result<(), String> {
        let Target::S3(upload) = &mut self.target else { return Ok(()) };
        if !self.started && self.first.len() + self.buffer.len() >= PART {
            let n = PART - self.first.len();
            self.first.extend(self.buffer.drain(..n));
            self.started = true;
            upload.part(self.first.clone())?;
        }
        while self.started && self.buffer.len() >= PART {
            let rest = self.buffer.split_off(PART);
            upload.part(std::mem::replace(&mut self.buffer, rest))?;
        }
        Ok(())
    }

    /// Keep it as it was written. Blocks until everything is stored. Returns the path and size.
    pub fn finish_plain(mut self) -> Result<(String, u64), String> {
        self.ship()?;
        match &mut self.target {
            Target::Local { file, root } => {
                let f = file.take().expect("open while recording");
                f.sync_all().map_err(|e| format!("finishing the recording: {e}"))?;
                drop(f);
                keep_local(root, &self.path)?;
            }
            Target::S3(upload) if !self.started => upload.whole(std::mem::take(&mut self.buffer))?,
            Target::S3(upload) => {
                if !self.buffer.is_empty() {
                    upload.part(std::mem::take(&mut self.buffer))?;
                }
                upload.complete(std::mem::take(&mut self.first))?;
            }
        }
        Ok((self.path, self.written))
    }

    /// Turn it into an ordinary MP4. Blocks until everything is stored.
    pub fn finish(mut self, mp4: &Muxer) -> Result<RecordingFile, String> {
        let in_memory = matches!(self.target, Target::S3(_)) && !self.started;
        let (head, tail) = mp4.finish((!in_memory).then_some(RESERVED));
        let size = head.len() as u64 + mp4.len() + tail.len() as u64;
        self.buffer.extend(&tail);
        self.ship()?;
        match &mut self.target {
            Target::Local { file, root } => {
                let mut f = file.take().expect("open while recording");
                let fail = |e: std::io::Error| format!("finishing the recording: {e}");
                f.write_all(&tail).map_err(fail)?;
                f.seek(SeekFrom::Start(0)).map_err(fail)?;
                f.write_all(&head).map_err(fail)?;
                f.sync_all().map_err(fail)?;
                drop(f);
                keep_local(root, &self.path)?;
            }
            Target::S3(upload) if in_memory => upload.whole([head, self.buffer].concat())?,
            Target::S3(upload) => {
                if !self.buffer.is_empty() {
                    upload.part(self.buffer)?;
                }
                self.first[..RESERVED].copy_from_slice(&head);
                upload.complete(self.first)?;
            }
        }
        Ok(RecordingFile { path: self.path, size, duration_ms: mp4.duration_ms() })
    }
}

fn keep_local(root: &Path, path: &str) -> Result<(), String> {
    let part = part_path(root, path);
    fs::rename(&part, root.join(path)).map_err(|e| format!("finishing the recording: {e}"))?;
    let _ = fs::remove_file(part.with_added_extension("json"));
    Ok(())
}

/// Replaced in one step, so that a crash never leaves half of it.
fn write_journal(part: &Path, info: &Mutex<RecordingInfo>) -> Result<(), String> {
    let json = serde_json::to_vec(&*info.lock()).expect("infos serialise");
    let (journal, new) = (part.with_added_extension("json"), part.with_added_extension("json-new"));
    let result = fs::write(&new, json).and_then(|()| fs::rename(&new, &journal));
    result.map_err(|e| format!("writing the recording: {e}"))
}

fn part_path(root: &Path, path: &str) -> PathBuf {
    root.join(path).with_added_extension(UNFINISHED)
}

enum Job {
    Part(Vec<u8>),
    /// What follows the last part so far.
    Tail(Vec<u8>),
    Whole(Vec<u8>),
    /// The new first part.
    Complete(Vec<u8>),
}

/// Runs an upload in the background.
struct Upload {
    jobs: Option<mpsc::Sender<Job>>,
    done: sync_mpsc::Receiver<Result<(), String>>,
}

impl Upload {
    fn start(s3: Arc<S3>, path: String, info: Arc<Mutex<RecordingInfo>>, rt: &Handle) -> Self {
        let (jobs, rx) = mpsc::channel(QUEUED_PARTS);
        let (tx, done) = sync_mpsc::channel();
        rt.spawn(async move {
            let _ = tx.send(upload(&s3, &path, info, rx).await);
        });
        Self { jobs: Some(jobs), done }
    }

    fn send(&mut self, job: Job) -> Result<(), String> {
        let sent = self.jobs.as_ref().is_some_and(|j| j.blocking_send(job).is_ok());
        if sent { Ok(()) } else { self.wait().and(Err("the upload stopped".into())) }
    }
    fn part(&mut self, data: Vec<u8>) -> Result<(), String> {
        self.send(Job::Part(data))
    }
    /// Skipped when the network is busy with more important data.
    fn tail(&mut self, data: Vec<u8>) {
        if let Some(j) = &self.jobs {
            let _ = j.try_send(Job::Tail(data));
        }
    }
    fn whole(&mut self, data: Vec<u8>) -> Result<(), String> {
        self.send(Job::Whole(data))?;
        self.wait()
    }
    fn complete(&mut self, first: Vec<u8>) -> Result<(), String> {
        self.send(Job::Complete(first))?;
        self.wait()
    }
    fn wait(&mut self) -> Result<(), String> {
        self.jobs = None;
        self.done.recv().unwrap_or(Err("the upload stopped".into()))
    }
}

/// The journal of one upload. Its lock is held while writing, so that a slow write can't bring a
/// deleted journal back.
struct Log<'a> {
    s3: &'a S3,
    path: &'a str,
    info: Arc<Mutex<RecordingInfo>>,
    /// Upload id, and parts before the tail.
    state: tokio::sync::Mutex<Option<(String, Option<usize>)>>,
}

impl Log<'_> {
    fn id(&self) -> String {
        self.info.lock().id.clone()
    }

    async fn write(&self, state: &(String, Option<usize>)) -> Result<(), String> {
        let info = self.info.lock().clone();
        let to = journal_path(&info.id);
        let (upload_id, tail_after) = state.clone();
        let j = Journal { info, path: self.path.into(), upload_id, tail_after, alive_at: now_ms() };
        self.s3.put(&to, serde_json::to_vec(&j).expect("journals serialise"), "application/json").await
    }

    async fn update(&self, upload_id: &str, tail_after: Option<usize>) -> Result<(), String> {
        let mut state = self.state.lock().await;
        self.write(state.insert((upload_id.into(), tail_after))).await
    }

    async fn heartbeat(&self) {
        loop {
            tokio::time::sleep(HEARTBEAT).await;
            if let Some(state) = &*self.state.lock().await
                && let Err(e) = self.write(state).await
            {
                warn!("could not update the recording's journal: {e}");
            }
        }
    }

    async fn remove(&self) {
        let Some((_, tail)) = self.state.lock().await.take() else { return };
        let id = self.id();
        if tail.is_some() {
            let _ = self.s3.delete(&tail_path(&id)).await;
        }
        if let Err(e) = self.s3.delete(&journal_path(&id)).await {
            warn!("could not remove the recording's journal: {e}");
        }
    }
}

async fn upload(
    s3: &S3,
    path: &str,
    info: Arc<Mutex<RecordingInfo>>,
    jobs: mpsc::Receiver<Job>,
) -> Result<(), String> {
    let log = Log { s3, path, info, state: tokio::sync::Mutex::new(None) };
    tokio::select! {
        r = upload_jobs(s3, path, &log, jobs) => r,
        () = log.heartbeat() => unreachable!("it never ends"),
    }
}

async fn upload_jobs(
    s3: &S3,
    path: &str,
    log: &Log<'_>,
    mut jobs: mpsc::Receiver<Job>,
) -> Result<(), String> {
    let mut id = String::new();
    let mut etags: Vec<String> = vec![];
    while let Some(job) = jobs.recv().await {
        if id.is_empty() && !matches!(job, Job::Whole(_)) {
            id = s3.create_upload(path).await?;
            log.update(&id, None).await?;
        }
        match job {
            Job::Part(data) => {
                etags.push(s3.upload_part(path, &id, etags.len() as u16 + 1, data).await?);
            }
            Job::Tail(data) => {
                // Only a safety net, so problems with it don't matter.
                let stored = s3.put(&tail_path(&log.id()), data, "application/octet-stream").await;
                if stored.is_ok() {
                    let _ = log.update(&id, Some(etags.len())).await;
                }
            }
            Job::Whole(data) => {
                s3.put(path, data, content_type(path)).await?;
                if !id.is_empty() {
                    let _ = s3.abort(path, &id).await;
                    log.remove().await;
                }
                return Ok(());
            }
            Job::Complete(first) => {
                etags[0] = s3.upload_part(path, &id, 1, first).await?;
                s3.complete(path, &id, &etags).await?;
                log.remove().await;
                return Ok(());
            }
        }
    }
    // The recorder died. Leave the parts and the journal for recovery.
    Err("the recording was abandoned".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::{Format, reserved_head};

    /// Set to test against a real server, e.g. `http://127.0.0.1:19000` for MinIO with its
    /// default keys. Everything else about S3 is tested in `tests/recording.rs`.
    fn minio() -> Option<Storage> {
        let endpoint = std::env::var("MEETKIT_TEST_S3").ok()?;
        let target = StorageTarget::S3 {
            endpoint,
            bucket: "meetkit-test".into(),
            region: "us-east-1".into(),
            access_key: "minioadmin".into(),
            secret_key: "minioadmin".into(),
            path_style: true,
        };
        Some(Storage::new(&target, Path::new("")).unwrap())
    }

    fn info(id: &str) -> Arc<Mutex<RecordingInfo>> {
        let v = serde_json::json!({
            "id": id, "room": "r", "mode": "live", "status": "active",
            "startedAt": 1, "durationMs": 5_000, "files": []
        });
        Arc::new(Mutex::new(serde_json::from_value(v).unwrap()))
    }

    /// Bytes that differ everywhere, so that misplaced parts are noticed.
    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        std::iter::repeat_with(|| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .take(len)
        .collect()
    }

    /// Writes `fragments` of about 1 MB. Returns all that was written.
    fn record(w: &mut Writer, fragments: u32) -> (Muxer, Vec<u8>) {
        let format = Format::Aac { rate: 48_000, config: vec![17, 144], delay: 0, bitrate: 1 };
        let (mut m, mut all) = Muxer::new(vec![format]);
        w.write(&all, 0).unwrap();
        for n in 0..fragments {
            m.push(0, &noise(1_000_003, n * 77 + 5), 1_024, true);
            let cut = m.cut();
            w.write(&cut, m.duration_ms()).unwrap();
            all.extend(cut);
        }
        (m, all)
    }

    async fn blocking<T: Send + 'static>(f: impl FnOnce(&Handle) -> T + Send + 'static) -> T {
        let rt = Handle::current();
        tokio::task::spawn_blocking(move || f(&rt)).await.unwrap()
    }

    async fn check_finishing(storage: Storage) {
        // Everything in one request, exactly two parts, and many parts.
        for fragments in [1, 9, 30] {
            let s = storage.clone();
            blocking(move |rt| {
                let path = format!("done/{fragments}.mp4");
                let i = info(&format!("done{fragments}"));
                let mut w = Writer::create(&s, path.clone(), reserved_head(), i, rt).unwrap();
                let (m, all) = record(&mut w, fragments);
                w.store_tail();
                let file = w.finish(&m).unwrap();
                let stored = s.get(&path, rt).unwrap();
                assert_eq!(stored.len() as u64, file.size);
                assert_eq!(&stored[4..8], b"ftyp");
                assert_eq!(&stored[36..40], b"moov");
                assert!(stored.ends_with(&all), "{fragments} fragments");
            })
            .await;
        }
        assert!(storage.recover(HashSet::new()).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn local_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/storage");
        let _ = fs::remove_dir_all(&root);
        let storage = Storage::Local(root.clone());
        check_finishing(storage.clone()).await;

        let s = storage.clone();
        let all = blocking(move |rt| {
            let mut w = Writer::create(&s, "lost/a.mp4".into(), reserved_head(), info("lost"), rt).unwrap();
            record(&mut w, 3).1
        })
        .await;
        // Not while it may still be written to.
        assert!(storage.recover(HashSet::new()).await.is_empty());
        let mine = HashSet::from(["lost".to_string()]);
        assert!(recover_folder(&root, &mine, Duration::ZERO).is_empty());
        let found = recover_folder(&root, &HashSet::new(), Duration::ZERO);
        assert_eq!(found[0].files[0].path, "lost/a.mp4");
        assert_eq!((found[0].status, found[0].duration_ms), (RecordingStatus::Complete, 64));
        let stored = fs::read(root.join("lost/a.mp4")).unwrap();
        assert!(stored.starts_with(&reserved_head()) && stored.ends_with(&all));
        assert_eq!(fs::read_dir(root.join("lost")).unwrap().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn s3() {
        let Some(storage) = minio() else {
            println!("skipped: MEETKIT_TEST_S3 is not set");
            return;
        };
        let Storage::S3(s3) = &storage else { unreachable!() };
        let create = s3.bucket.create_bucket(&s3.credentials);
        let _ = s3.send(Method::PUT, create, vec![], None).await;
        check_finishing(storage.clone()).await;

        // (fragments before the tail, fragments after it, whether the tail is of use)
        for (n, before, after, tail) in [(1, 2, 0, true), (2, 20, 0, true), (3, 6, 20, false)] {
            let (s, id) = (storage.clone(), format!("lost{n}"));
            let path = format!("lost/{n}.mp4");
            let (p, i) = (path.clone(), id.clone());
            let (sent, all) = blocking(move |rt| {
                let mut w = Writer::create(&s, p, reserved_head(), info(&i), rt).unwrap();
                let mut all = record(&mut w, before).1;
                w.store_tail();
                let more = noise(after * 1_000_003, 3);
                w.write(&more, 5).unwrap();
                all.extend(&more);
                // Let uploads finish, then die.
                std::thread::sleep(Duration::from_millis(1_500));
                let unsent = if tail { 0 } else { w.buffer.len() };
                (all.len() - unsent, all)
            })
            .await;
            let later = now_ms() + ABANDONED_MS + 1;
            assert!(s3.recover(&HashSet::new(), now_ms()).await.is_empty());
            assert!(s3.recover(&HashSet::from([id.clone()]), later).await.is_empty());
            let found = s3.recover(&HashSet::new(), later).await;
            assert_eq!((found.len(), found[0].status), (1, RecordingStatus::Complete));
            let stored = s3.get(&path).await.unwrap();
            assert_eq!(found[0].files[0].size, stored.len() as u64);
            assert!(stored[RESERVED..] == all[..sent], "{path}");
            assert!(s3.recover(&HashSet::new(), later).await.is_empty());
        }
    }
}
