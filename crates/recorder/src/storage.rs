//! Where recordings go: a folder, or S3-compatible storage.
//!
//! Uploads happen while recording, in parts, so nothing big is kept in memory or on disk. A small
//! journal next to them lets another process finish the file if this one dies. Once a minute the
//! data that doesn't fill a part yet is stored too, so a crash costs a minute at most.
//!
//! Videos that have yet to be made have a job file, for the same reason. While a process lives, it
//! keeps renewing the time in its job files. When that gets old, another process takes the job.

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

use crate::Job as ComposeJob;
use crate::mp4::{Muxer, RESERVED};
use crate::raw::Pieces;

/// R2 wants all parts but the last to be the same size. S3 wants at least 5 MiB.
const PART: usize = 8 << 20;
/// Parts waiting for a slow network before the encoder is held up.
const QUEUED_PARTS: usize = 4;
const SIGNED_FOR: Duration = Duration::from_secs(3_600);
const JOURNAL: &str = ".meetkit/active/";
const JOBS: &str = ".meetkit/jobs/";
const HEARTBEAT: Duration = Duration::from_secs(60);
/// A journal untouched for this long belongs to a process that is gone.
const ABANDONED_MS: u64 = 300_000;
/// The same if someone asks for the recording: three heartbeats.
const ASKED_ABANDONED_MS: u64 = 180_000;
/// After this, stop trying to finish a recording.
const HOPELESS_MS: u64 = 48 * 3_600_000;
/// The same for local files, which grow every few seconds.
const LOCAL_ABANDONED: Duration = Duration::from_secs(15);
const LOCAL_HEARTBEAT: Duration = Duration::from_secs(5);
const UNFINISHED: &str = "meetkit-part";
pub const NOTHING: &str = "nothing had been stored of this recording yet";
const INTERRUPTED: &str = "interrupted: up to a minute at the end may be missing";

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

/// A recording that was cut off, or whose video was.
pub struct CutOff {
    pub info: RecordingInfo,
    /// The raw recording.
    pub path: String,
    /// How long to wait until it is certain that nobody is working on it any more.
    pub wait: Duration,
    left: Left,
}

/// What there is to clean up.
enum Left {
    Upload(Journal),
    /// The recording is complete, and this is half a video.
    Video(Journal),
    Part(PathBuf),
    /// Only the note about what was to be done.
    Job,
}

#[derive(Serialize, Deserialize)]
struct JobFile {
    job: ComposeJob,
    owner: String,
    /// 0 means that anyone may take it.
    alive_at: u64,
}

fn job_path(id: &str) -> String {
    format!("{JOBS}{id}.json")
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

    pub async fn delete(&self, path: &str) -> Result<(), String> {
        match self {
            Self::Local(root) => {
                fs::remove_file(root.join(path)).map_err(|e| format!("deleting {path}: {e}"))
            }
            Self::S3(s3) => s3.delete(path).await,
        }
    }

    /// `None` if there is no such file.
    pub async fn size(&self, path: &str) -> Result<Option<u64>, String> {
        match self {
            Self::Local(root) => Ok(fs::metadata(root.join(path)).ok().map(|m| m.len())),
            Self::S3(s3) => {
                let found = s3.list(path).await?;
                Ok(found.into_iter().find(|(key, _)| key == path).map(|(_, size)| size))
            }
        }
    }

    /// Whether someone was still writing the file at `path` when they were last heard of.
    pub async fn is_unfinished(&self, id: &str, path: &str) -> bool {
        match self {
            Self::Local(root) => part_path(root, path).exists(),
            Self::S3(s3) => s3.get(&journal_path(id)).await.is_ok(),
        }
    }

    /// Clear away what is left of an attempt to make the video at `path`.
    pub async fn discard(&self, id: &str, path: &str) {
        match self {
            Self::Local(root) => {
                let part = part_path(root, path);
                let _ = fs::remove_file(part.with_added_extension("json"));
                let _ = fs::remove_file(part);
            }
            Self::S3(s3) => {
                let Ok(body) = s3.get(&journal_path(id)).await else { return };
                if let Ok(j) = serde_json::from_slice::<Journal>(&body)
                    && j.path == path
                {
                    s3.discard(&j).await;
                }
            }
        }
    }

    /// How often to look for what others left behind.
    pub fn recovery_interval(&self) -> Duration {
        if matches!(self, Self::Local(_)) { LOCAL_ABANDONED } else { HEARTBEAT }
    }

    /// How often to renew job files.
    pub fn heartbeat(&self) -> Duration {
        if matches!(self, Self::Local(_)) { LOCAL_HEARTBEAT } else { HEARTBEAT }
    }

    pub async fn save_job(&self, job: &ComposeJob, owner: &str, alive_at: u64) {
        let path = job_path(&job.info.id);
        let file = JobFile { job: job.clone(), owner: owner.into(), alive_at };
        let json = serde_json::to_vec(&file).expect("jobs serialise");
        let saved = match self {
            Self::Local(root) => {
                let target = root.join(path);
                let new = target.with_added_extension("new");
                create_parent(&target).and_then(|()| {
                    fs::write(&new, json).and_then(|()| fs::rename(&new, &target)).map_err(|e| e.to_string())
                })
            }
            Self::S3(s3) => s3.put(&path, json, "application/json").await,
        };
        if let Err(e) = saved {
            warn!(id = job.info.id, "could not save what to do with a recording: {e}");
        }
    }

    pub async fn delete_job(&self, id: &str) {
        if let Err(e) = self.delete(&job_path(id)).await {
            warn!(id, "could not delete a finished job: {e}");
        }
    }

    pub async fn load_job(&self, id: &str) -> Option<ComposeJob> {
        self.read_job(&job_path(id)).await.map(|f| f.job)
    }

    async fn read_job(&self, path: &str) -> Option<JobFile> {
        let json = match self {
            Self::Local(root) => fs::read(root.join(path)).ok()?,
            Self::S3(s3) => s3.get(path).await.ok()?,
        };
        serde_json::from_slice(&json).ok()
    }

    /// Take over the jobs of processes that are gone.
    pub async fn adopt_jobs(&self, mine: &HashSet<String>, owner: &str) -> Vec<ComposeJob> {
        let (files, limit): (Vec<String>, u64) = match self {
            Self::Local(root) => {
                let found = fs::read_dir(root.join(JOBS)).into_iter().flatten().flatten();
                let names = found.filter_map(|e| e.file_name().into_string().ok());
                let files = names.filter(|n| n.ends_with(".json")).map(|n| format!("{JOBS}{n}"));
                (files.collect(), LOCAL_ABANDONED.as_millis() as u64)
            }
            Self::S3(s3) => match s3.list(JOBS).await {
                Ok(found) => (found.into_iter().map(|(key, _)| key).collect(), ABANDONED_MS),
                Err(e) => {
                    warn!("can't look for unfinished jobs: {e}");
                    return vec![];
                }
            },
        };
        let mut taken = vec![];
        for path in files {
            let Some(f) = self.read_job(&path).await else { continue };
            if !mine.contains(&f.job.info.id) && now_ms().saturating_sub(f.alive_at) > limit {
                self.save_job(&f.job, owner, now_ms()).await;
                taken.push((path, f.job));
            }
        }
        if matches!(self, Self::S3(_)) && !taken.is_empty() {
            // Others may have had the same idea. The last one to write gets it.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let mut out = vec![];
        for (path, job) in taken {
            if self.read_job(&path).await.is_some_and(|f| f.owner == owner) {
                info!(id = job.info.id, "took over a job");
                out.push(job);
            }
        }
        out
    }

    /// Look for a recording that was cut off, by its id or by the path of the raw file.
    pub async fn find_cut_off(&self, id_or_path: &str) -> Result<Option<CutOff>, String> {
        let wait = |alive_at: u64, limit: u64| {
            Duration::from_millis(limit.saturating_sub(now_ms().saturating_sub(alive_at)))
        };
        match self {
            Self::Local(root) => {
                let (root, wanted) = (root.clone(), id_or_path.to_owned());
                let look = move || {
                    let mut all = unfinished(&root).into_iter();
                    all.find_map(|(part, info)| {
                        let path = stored_as(&root, &part);
                        let ours = info.id == wanted || path == wanted;
                        if !ours || info.status == RecordingStatus::Composing {
                            return None;
                        }
                        let wait = LOCAL_ABANDONED.saturating_sub(quiet_for(&part));
                        Some(CutOff { info, path, wait, left: Left::Part(part) })
                    })
                };
                let found = tokio::task::spawn_blocking(look).await.map_err(|e| e.to_string())?;
                if found.is_some() {
                    return Ok(found);
                }
            }
            Self::S3(s3) => {
                for (key, _) in s3.list(JOURNAL).await? {
                    // It may have been finished just now.
                    let Ok(body) = s3.get(&key).await else { continue };
                    let Ok(j) = serde_json::from_slice::<Journal>(&body) else { continue };
                    let video = j.info.status == RecordingStatus::Composing;
                    let raw = if video { j.info.raw_file.as_ref().map(|f| &f.path) } else { Some(&j.path) };
                    let Some(path) = raw.cloned() else { continue };
                    if j.info.id != id_or_path && path != id_or_path {
                        continue;
                    }
                    let (info, wait) = (j.info.clone(), wait(j.alive_at, ASKED_ABANDONED_MS));
                    let left = if video { Left::Video(j) } else { Left::Upload(j) };
                    return Ok(Some(CutOff { info, path, wait, left }));
                }
            }
        }
        let Some(f) = self.read_job(&job_path(id_or_path)).await else { return Ok(None) };
        let limit = match self {
            Self::Local(_) => LOCAL_ABANDONED.as_millis() as u64,
            Self::S3(_) => ASKED_ABANDONED_MS,
        };
        let (info, path, wait) = (f.job.info, f.job.source, wait(f.alive_at, limit));
        Ok(Some(CutOff { info, path, wait, left: Left::Job }))
    }

    /// Complete the raw file from what was stored of it. Afterwards nobody else will.
    pub async fn finish_cut_off(&self, c: CutOff) -> Result<RecordingInfo, String> {
        let CutOff { mut info, path, left, .. } = c;
        let finished = match (self, &left) {
            (Self::S3(s3), Left::Upload(j)) => {
                let done = s3.finish_abandoned(j).await;
                if done.is_ok() {
                    s3.forget(&j.info.id).await;
                }
                done.map(Some)
            }
            (Self::S3(s3), Left::Video(j)) => {
                s3.discard(j).await;
                Ok(None)
            }
            (Self::Local(root), Left::Part(part)) => finish_part(root, part).map(|(_, size)| Some(size)),
            _ => Ok(None),
        };
        let size = match finished {
            Ok(Some(size)) => size,
            // It was complete already, or someone was faster.
            other => match self.size(&path).await? {
                Some(size) => size,
                None => return Err(other.err().unwrap_or_else(|| NOTHING.into())),
            },
        };
        if !matches!(left, Left::Video(_)) {
            info.error = Some(INTERRUPTED.into());
        }
        let _ = self.delete(&job_path(&info.id)).await;
        info.ended_at.get_or_insert_with(now_ms);
        info.raw_file = Some(RecordingFile { path, size, duration_ms: info.duration_ms });
        info.status = RecordingStatus::Queued;
        info.files = vec![];
        info.progress = None;
        Ok(info)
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
        let found = match self.list(JOURNAL).await {
            Ok(found) => found,
            Err(e) => {
                warn!("can't look for unfinished recordings: {e}");
                return out;
            }
        };
        for (key, _) in found {
            let Ok(body) = self.get(&key).await else { continue };
            let Ok(j) = serde_json::from_slice::<Journal>(&body) else { continue };
            let age = now.saturating_sub(j.alive_at);
            if active.contains(&j.info.id) || age < ABANDONED_MS {
                continue;
            }
            if j.info.status == RecordingStatus::Composing {
                // The video is made again from the start.
                self.discard(&j).await;
                continue;
            }
            let result = match self.finish_abandoned(&j).await {
                Err(e) if age < HOPELESS_MS => {
                    warn!(id = j.info.id, "could not finish a recording yet: {e}");
                    continue;
                }
                r => r,
            };
            self.forget(&j.info.id).await;
            out.push(recovered(j.info, &j.path, result));
        }
        out
    }

    /// Keys and sizes, up to 1,000 of them.
    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>, String> {
        let mut list = self.bucket.list_objects_v2(Some(&self.credentials));
        list.with_prefix(prefix.to_owned());
        let r = self.send(Method::GET, list, vec![], None).await?;
        let found =
            ListObjectsV2::parse_response(&String::from_utf8_lossy(&r.body)).map_err(|e| e.to_string())?;
        Ok(found.contents.into_iter().map(|o| (o.key, o.size.unwrap_or(0))).collect())
    }

    async fn discard(&self, j: &Journal) {
        let _ = self.abort(&j.path, &j.upload_id).await;
        self.forget(&j.info.id).await;
    }

    async fn forget(&self, id: &str) {
        let _ = self.delete(&tail_path(id)).await;
        let _ = self.delete(&journal_path(id)).await;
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
            return Err(NOTHING.into());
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
            info.error = Some(INTERRUPTED.into());
        }
        Err(e) => {
            warn!(id = info.id, path, "could not recover a recording: {e}");
            info.status = RecordingStatus::Failed;
            info.error = Some(format!("interrupted: {e}"));
        }
    }
    info
}

/// Files below `root` that were never finished, with what is known of them.
fn unfinished(root: &Path) -> Vec<(PathBuf, RecordingInfo)> {
    let mut out = vec![];
    let mut folders = vec![root.to_owned()];
    while let Some(dir) = folders.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == UNFINISHED)
                // The journal is beside it, with one more extension.
                && let Ok(json) = fs::read(path.with_added_extension("json"))
                && let Ok(info) = serde_json::from_slice(&json)
            {
                out.push((path, info));
            }
        }
    }
    out
}

/// How long ago something was written to it.
fn quiet_for(part: &Path) -> Duration {
    let modified = fs::metadata(part).and_then(|m| m.modified());
    modified.map_or(Duration::MAX, |t| t.elapsed().unwrap_or_default())
}

/// The path of an unfinished file once it is finished.
fn stored_as(root: &Path, part: &Path) -> String {
    let done = part.with_extension("");
    done.strip_prefix(root).unwrap_or(&done).to_string_lossy().replace('\\', "/")
}

/// Its path and size.
fn finish_part(root: &Path, part: &Path) -> Result<(String, u64), String> {
    let path = stored_as(root, part);
    let size = fs::metadata(part).map_err(|e| e.to_string())?.len();
    keep_local(root, &path)?;
    Ok((path, size))
}

fn recover_folder(root: &Path, active: &HashSet<String>, quiet: Duration) -> Vec<RecordingInfo> {
    let mut out = vec![];
    for (part, info) in unfinished(root) {
        if active.contains(&info.id) || quiet_for(&part) < quiet {
            continue;
        }
        let journal = part.with_added_extension("json");
        if info.status == RecordingStatus::Composing {
            // The video is made again from the start.
            let _ = fs::remove_file(&part);
            let _ = fs::remove_file(&journal);
            continue;
        }
        let result = finish_part(root, &part).map(|(_, size)| size);
        let _ = fs::remove_file(&journal);
        out.push(recovered(info, &stored_as(root, &part), result));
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
            "id": id, "room": "r", "mode": "composed", "status": "active",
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

    async fn check_jobs(storage: Storage) {
        let job = ComposeJob {
            info: info("job").lock().clone(),
            source: "raw/job.mkraw".into(),
            options: Default::default(),
            delete_source: true,
            webhooks: vec![],
            room: None,
            attempts: 0,
        };
        let none = HashSet::new();
        storage.save_job(&job, "a", now_ms()).await;
        assert_eq!(storage.load_job("job").await.unwrap().source, job.source);
        assert!(storage.adopt_jobs(&none, "b").await.is_empty(), "taken from a living process");
        // Of two that want it, one gets it.
        storage.save_job(&job, "a", 0).await;
        let (b, c) = tokio::join!(storage.adopt_jobs(&none, "b"), storage.adopt_jobs(&none, "c"));
        assert_eq!(b.len() + c.len(), 1);
        storage.delete_job("job").await;
        assert!(storage.load_job("job").await.is_none());

        // Half a video is thrown away, both when someone tries again and when nobody does.
        for again in [true, false] {
            let s = storage.clone();
            blocking(move |rt| {
                let i = info("half");
                i.lock().status = RecordingStatus::Composing;
                let mut w = Writer::create(&s, "half.mp4".into(), reserved_head(), i, rt).unwrap();
                record(&mut w, 9);
                w.store_tail();
                std::thread::sleep(Duration::from_millis(1_000));
            })
            .await;
            assert!(storage.is_unfinished("half", "half.mp4").await);
            if again {
                storage.discard("half", "half.mp4").await;
            } else {
                let found = match &storage {
                    Storage::Local(root) => recover_folder(root, &none, Duration::ZERO),
                    Storage::S3(s3) => s3.recover(&none, now_ms() + ABANDONED_MS + 1).await,
                };
                assert!(found.is_empty(), "{found:?}");
            }
            assert!(!storage.is_unfinished("half", "half.mp4").await);
            assert_eq!(storage.size("half.mp4").await, Ok(None));
        }
    }

    /// Whoever asks for a recording that was cut off gets what was stored of it.
    async fn check_cut_off(storage: Storage) {
        let s = storage.clone();
        let all = blocking(move |rt| {
            let mut w = Writer::create(&s, "cut/a.mkraw".into(), vec![], info("cut"), rt).unwrap();
            let data = noise(PART + 1_000_003, 3);
            w.write(&data, 5).unwrap();
            w.store_tail();
            std::thread::sleep(Duration::from_millis(1_500));
            data
        })
        .await;
        let job = ComposeJob {
            info: info("cut").lock().clone(),
            source: "cut/a.mkraw".into(),
            options: Default::default(),
            delete_source: true,
            webhooks: vec![],
            room: None,
            attempts: 0,
        };
        storage.save_job(&job, "a", now_ms()).await;
        assert!(storage.find_cut_off("other").await.unwrap().is_none());
        for name in ["cut", "cut/a.mkraw"] {
            let found = storage.find_cut_off(name).await.unwrap().unwrap();
            assert_eq!((found.info.id.as_str(), found.path.as_str()), ("cut", "cut/a.mkraw"));
            assert!(!found.wait.is_zero(), "it may still be running");
        }
        let found = storage.find_cut_off("cut").await.unwrap().unwrap();
        let late = storage.find_cut_off("cut").await.unwrap().unwrap();
        for c in [found, late] {
            // The second one comes too late, which does no harm.
            let done = storage.finish_cut_off(c).await.unwrap();
            assert_eq!(
                (done.status, done.raw_file.unwrap().size),
                (RecordingStatus::Queued, all.len() as u64)
            );
        }
        let s = storage.clone();
        assert!(blocking(move |rt| s.get("cut/a.mkraw", rt)).await.unwrap() == all);
        // Nobody else will do it again.
        assert!(storage.find_cut_off("cut").await.unwrap().is_none());
        assert!(storage.load_job("cut").await.is_none());

        // The recording was complete, but nobody made its video.
        storage.save_job(&job, "a", 0).await;
        let found = storage.find_cut_off("cut").await.unwrap().unwrap();
        assert!(found.wait.is_zero());
        assert_eq!(storage.finish_cut_off(found).await.unwrap().raw_file.unwrap().size, all.len() as u64);

        // The same, but it died while making the video.
        let raw = RecordingFile { path: "cut/a.mkraw".into(), size: all.len() as u64, duration_ms: 5 };
        let s = storage.clone();
        let half = raw.clone();
        blocking(move |rt| {
            let i = info("cut");
            i.lock().status = RecordingStatus::Composing;
            i.lock().raw_file = Some(half);
            let mut w = Writer::create(&s, "cut/half.mp4".into(), reserved_head(), i, rt).unwrap();
            record(&mut w, 9);
            w.store_tail();
            std::thread::sleep(Duration::from_millis(1_000));
        })
        .await;
        if let Storage::S3(_) = &storage {
            let found = storage.find_cut_off("cut").await.unwrap().unwrap();
            assert_eq!(storage.finish_cut_off(found).await.unwrap().raw_file.unwrap().size, raw.size);
            assert!(!storage.is_unfinished("cut", "cut/half.mp4").await);
        }
        storage.discard("cut", "cut/half.mp4").await;

        // Nothing at all was stored.
        storage.save_job(&ComposeJob { source: "cut/none".into(), ..job }, "a", 0).await;
        let found = storage.find_cut_off("cut").await.unwrap().unwrap();
        assert_eq!(storage.finish_cut_off(found).await.unwrap_err(), NOTHING);
        storage.delete_job("cut").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn local_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/storage");
        let _ = fs::remove_dir_all(&root);
        let storage = Storage::Local(root.clone());
        check_finishing(storage.clone()).await;
        check_jobs(storage.clone()).await;
        check_cut_off(storage.clone()).await;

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
        check_jobs(storage.clone()).await;
        check_cut_off(storage.clone()).await;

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
