//! Makes the videos of recordings that have ended, a few at a time.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use meetkit_protocol::{RecordingInfo, RecordingStatus, RoomInfo, WebhookEvent, WebhookKind, now_ms};
use meetkit_recorder::{Job, RecorderService};
use parking_lot::Mutex;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::queue::{HEARTBEAT, SharedQueue, Ticket};
use crate::recordings::Known;
use crate::webhook::Webhooks;

/// A recording that takes the process down each time must not do so forever.
const ATTEMPTS: u32 = 3;
/// How often to look for a job in Redis.
const POLL: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(2);
/// Percent between two messages about the progress of a video, and the least time.
const PROGRESS_STEP: u32 = 10;
const PROGRESS_PAUSE: Duration = Duration::from_secs(2);

pub struct Composer {
    recorder: Arc<RecorderService>,
    webhooks: Webhooks,
    known: Arc<Known>,
    /// The queue that other servers use too.
    shared: Option<SharedQueue>,
    /// False if only other servers make videos.
    composes: bool,
    limit: usize,
    permits: Arc<Semaphore>,
    /// Jobs that nobody but this process knows of, until their result has been delivered.
    mine: Mutex<HashMap<String, Job>>,
    waiting: Mutex<VecDeque<String>>,
    added: Notify,
    /// Videos being made.
    making: AtomicUsize,
    /// Jobs from Redis being worked on.
    taken: AtomicUsize,
    /// Take nothing more from Redis, and give back what we have.
    leaving: AtomicBool,
    /// Start nothing any more.
    stopping: AtomicBool,
}

impl Composer {
    pub fn new(
        recorder: Arc<RecorderService>,
        webhooks: Webhooks,
        known: Arc<Known>,
        shared: Option<SharedQueue>,
        composes: bool,
        limit: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            recorder,
            webhooks,
            known,
            shared,
            composes,
            limit,
            permits: Arc::new(Semaphore::new(limit)),
            mine: Default::default(),
            waiting: Default::default(),
            added: Notify::new(),
            making: Default::default(),
            taken: Default::default(),
            leaving: Default::default(),
            stopping: Default::default(),
        })
    }

    pub fn add(self: &Arc<Self>, mut job: Job) {
        if job.webhooks.is_empty() {
            job.webhooks = self.webhooks.configured().to_vec();
        }
        let local = self.recorder.is_local(&job.options);
        if local && !self.composes && !job.info.status.is_finished() {
            fail(&mut job, "videos are made on another server, which can't read local files");
        }
        self.known.put(job.info.clone());
        self.mine.lock().insert(job.info.id.clone(), job.clone());
        self.recorder.note_job(&job);
        let hand_over = self.shared.is_some() && !local;
        if !hand_over {
            self.waiting.lock().push_back(job.info.id.clone());
            self.added.notify_one();
        }
        let this = self.clone();
        tokio::spawn(async move {
            this.recorder.write_job(&job.info.id).await;
            if hand_over {
                this.hand_over(job).await;
            }
        });
    }

    async fn hand_over(&self, mut job: Job) {
        let Some(queue) = &self.shared else { return };
        self.recorder.name_storage(&mut job);
        let id = &job.info.id;
        let mut warned = false;
        loop {
            if self.stopping.load(Relaxed) {
                // The next process takes care of it.
                return;
            }
            // After a crash, a job may turn up here again although it was done long ago.
            let added = match queue.status(id).await {
                Ok(Some(info)) if info.status.is_finished() => {
                    self.known.put(info);
                    Ok(())
                }
                Ok(_) => queue.add(&job).await,
                Err(e) => Err(e),
            };
            let Err(e) = added else { break };
            if !std::mem::replace(&mut warned, true) {
                warn!(id, "{e}. The recording is safe and waits until it can be queued");
            }
            tokio::time::sleep(RETRY).await;
        }
        self.recorder.forget_job(id).await;
        self.mine.lock().remove(id);
    }

    // ---------------------------------------------------------------- our own jobs

    /// Do the jobs that no other server knows of. Runs until it is aborted.
    pub async fn work(self: Arc<Self>) {
        loop {
            while self.waiting.lock().is_empty() {
                self.added.notified().await;
            }
            let permit = self.permits.clone().acquire_owned().await.expect("never closed");
            let id = self.waiting.lock().pop_front();
            let job = id.and_then(|id| self.mine.lock().get(&id).cloned());
            if let Some(job) = job {
                tokio::spawn(self.clone().run(job, permit));
            }
        }
    }

    async fn run(self: Arc<Self>, mut job: Job, permit: OwnedSemaphorePermit) {
        let id = job.info.id.clone();
        if !job.info.status.is_finished() {
            job.attempts += 1;
            if job.attempts > ATTEMPTS {
                fail(&mut job, "the server stopped each time it tried to make the video");
            } else {
                self.recorder.save_job(&job).await;
                let making = Making::new(&self.making);
                let made = if self.stopping.load(Relaxed) { None } else { self.compose(&job).await };
                drop(making);
                let Some(info) = made else {
                    // Being stopped isn't its fault.
                    job.attempts -= 1;
                    self.recorder.save_job(&job).await;
                    return;
                };
                job.info = info;
            }
            self.known.put(job.info.clone());
            self.mine.lock().insert(id.clone(), job.clone());
            self.recorder.save_job(&job).await;
        }
        if job.info.status == RecordingStatus::Complete {
            self.recorder.delete_source(&job).await;
        }
        drop(permit);
        self.announce(&job).await;
        self.recorder.forget_job(&id).await;
        self.mine.lock().remove(&id);
    }

    // ---------------------------------------------------------------- jobs from Redis

    /// Do the jobs in Redis. Runs until it is aborted.
    pub async fn share(self: Arc<Self>) {
        let Some(queue) = &self.shared else { return };
        let mut reachable = true;
        while !self.leaving.load(Relaxed) {
            // Take a job only when we can begin at once. Until then it is free for others.
            let permit = self.permits.clone().acquire_owned().await.expect("never closed");
            // Counted first, so that whoever waits for us to leave doesn't miss it.
            self.taken.fetch_add(1, Relaxed);
            let taken = queue.take().await;
            if reachable != taken.is_ok() {
                reachable = !reachable;
                match &taken {
                    Ok(_) => info!("Redis is back"),
                    Err(e) => warn!("{e}. Trying again until it works"),
                }
            }
            if let Ok(Some((ticket, job))) = taken {
                tokio::spawn(self.clone().run_shared(ticket, job, permit));
                continue;
            }
            self.taken.fetch_sub(1, Relaxed);
            drop(permit);
            tokio::time::sleep(if reachable { POLL } else { RETRY }).await;
        }
    }

    async fn run_shared(self: Arc<Self>, ticket: Ticket, mut job: Job, permit: OwnedSemaphorePermit) {
        let queue = self.shared.as_ref().expect("the job came from there");
        let ours = self.make(queue, &ticket, &mut job).await;
        self.taken.fetch_sub(1, Relaxed);
        drop(permit);
        if !ours {
            return;
        }
        let delivered = self.announce(&job);
        tokio::pin!(delivered);
        loop {
            tokio::select! {
                () = &mut delivered => break,
                () = tokio::time::sleep(HEARTBEAT) => {
                    let _ = queue.beat(&ticket, &job.info).await;
                }
            }
        }
        while let Err(e) = queue.done(&ticket).await {
            warn!(id = job.info.id, "{e}");
            tokio::time::sleep(RETRY).await;
        }
    }

    /// Make the video and keep the outcome. False if the job is someone else's now.
    async fn make(&self, queue: &SharedQueue, ticket: &Ticket, job: &mut Job) -> bool {
        let id = job.info.id.clone();
        if !job.info.status.is_finished() {
            if job.attempts > ATTEMPTS {
                fail(job, "every server that tried to make the video stopped");
            } else {
                let Some(info) = self.compose_shared(queue, ticket, job).await else { return false };
                job.info = info;
            }
            // The raw recording may only go once everyone can see that it isn't needed any more.
            loop {
                match queue.store(ticket, job).await {
                    Ok(true) => break,
                    Ok(false) => {
                        warn!(id, "another server has taken over this job");
                        return false;
                    }
                    Err(e) => warn!(id, "{e}"),
                }
                tokio::time::sleep(RETRY).await;
            }
        }
        self.known.put(job.info.clone());
        if job.info.status == RecordingStatus::Complete {
            self.recorder.delete_source(job).await;
        }
        true
    }

    async fn compose_shared(&self, queue: &SharedQueue, ticket: &Ticket, job: &Job) -> Option<RecordingInfo> {
        let id = &job.info.id;
        let _making = Making::new(&self.making);
        let composed = self.compose(job);
        tokio::pin!(composed);
        let mut beat = tokio::time::interval(HEARTBEAT);
        let mut look = tokio::time::interval(Duration::from_millis(200));
        let mut lost = false;
        loop {
            tokio::select! {
                made = &mut composed => {
                    if made.is_none() && !lost {
                        match queue.release(ticket, &job.info).await {
                            Ok(_) => info!(id, "gave a job back"),
                            Err(e) => warn!(id, "{e}"),
                        }
                    }
                    return made;
                }
                _ = beat.tick() => {
                    let start = || RecordingInfo { progress: Some(0), ..job.info.clone() };
                    let mut info = self.recorder.composing(id).unwrap_or_else(start);
                    info.status = RecordingStatus::Composing;
                    match queue.beat(ticket, &info).await {
                        Ok(true) => {}
                        Ok(false) => lost = true,
                        Err(e) => warn!(id, "{e}"),
                    }
                }
                // Again and again, because it may only just be starting.
                _ = look.tick() => {
                    if lost || self.leaving.load(Relaxed) {
                        self.recorder.abort(id);
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- all jobs

    /// Make the video, and tell the backend how it goes.
    async fn compose(&self, job: &Job) -> Option<RecordingInfo> {
        let progress = async {
            let start = RecordingInfo {
                status: RecordingStatus::Composing,
                duration_ms: 0,
                progress: Some(0),
                ..job.info.clone()
            };
            let mut told = 0;
            self.tell_progress(job, start);
            loop {
                tokio::time::sleep(PROGRESS_PAUSE).await;
                let Some(info) = self.recorder.composing(&job.info.id) else { continue };
                if info.progress.is_some_and(|p| p >= told + PROGRESS_STEP) {
                    told = info.progress.unwrap_or(told) / PROGRESS_STEP * PROGRESS_STEP;
                    self.tell_progress(job, info);
                }
            }
        };
        tokio::select! {
            made = self.recorder.compose(job) => made,
            () = progress => unreachable!("it goes on forever"),
        }
    }

    fn tell_progress(&self, job: &Job, info: RecordingInfo) {
        let id = meetkit_core::new_id("EV");
        self.webhooks.send_to(event(id, WebhookKind::RecordingComposing, job, info), &job.webhooks);
    }

    async fn announce(&self, job: &Job) {
        // Always the same id, so that a backend can tell if it hears it twice.
        let id = job.info.id.replacen("RE_", "EV_", 1);
        let event = event(id, WebhookKind::RecordingEnded, job, job.info.clone());
        self.webhooks.deliver(event, &job.webhooks).await;
    }

    /// Recordings that wait for their video, and those whose video is being made. False if there
    /// is a Redis that can't be reached.
    pub async fn jobs(&self) -> (Vec<RecordingInfo>, Vec<RecordingInfo>, Option<bool>) {
        let (mut all, connected) = match &self.shared {
            None => (vec![], None),
            Some(queue) => match queue.list().await {
                Ok(all) => (all, Some(true)),
                Err(e) => {
                    warn!("{e}");
                    (vec![], Some(false))
                }
            },
        };
        let order: HashMap<String, usize> =
            self.waiting.lock().iter().enumerate().map(|(n, id)| (id.clone(), n)).collect();
        let mut mine: Vec<_> = self.mine.lock().values().map(|j| j.info.clone()).collect();
        mine.retain(|m| all.iter().all(|a| a.id != m.id));
        mine.sort_by_key(|i| (order.get(&i.id).copied(), i.ended_at));
        all.extend(mine);
        // Of our own videos we know better than Redis.
        let now = all.into_iter().map(|i| self.recorder.composing(&i.id).unwrap_or(i));
        let (composing, mut queued): (Vec<_>, Vec<_>) =
            now.partition(|i| i.status == RecordingStatus::Composing);
        queued.retain(|i| i.status == RecordingStatus::Queued);
        (queued, composing, connected)
    }

    /// How many videos may be made here at the same time.
    pub fn limit(&self) -> usize {
        if self.composes { self.limit } else { 0 }
    }

    /// The newest that is known of a recording that has ended.
    pub async fn refresh(&self, info: RecordingInfo) -> RecordingInfo {
        if info.status.is_finished() {
            return info;
        }
        match self.recorder.composing(&info.id) {
            Some(now) => now,
            None => self.ask(&info.id).await.unwrap_or(info),
        }
    }

    /// What other servers have to say about a recording.
    pub async fn ask(&self, id: &str) -> Option<RecordingInfo> {
        let queue = self.shared.as_ref()?;
        match queue.status(id).await {
            Ok(Some(info)) => {
                if info.status.is_finished() {
                    self.known.put(info.clone());
                }
                Some(info)
            }
            Ok(None) => None,
            Err(e) => {
                warn!(id, "{e}");
                None
            }
        }
    }

    /// How many videos are being made here.
    pub fn running(&self) -> usize {
        self.making.load(Relaxed)
    }

    /// Includes the jobs in Redis. `None` if that can't be reached.
    pub async fn waiting(&self) -> Option<u64> {
        let here = self.waiting.lock().len() as u64;
        match &self.shared {
            Some(queue) => queue.waiting().await.ok().map(|n| n + here),
            None => Some(here),
        }
    }

    /// Give the jobs from Redis to other servers.
    pub async fn leave(&self) {
        self.leaving.store(true, Relaxed);
        let limit = Instant::now() + Duration::from_secs(10);
        while self.taken.load(Relaxed) > 0 && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Finish what can be finished by then. The rest is left for the next process.
    pub async fn stop(self: &Arc<Self>, deadline: Instant) {
        let unfinished = || -> Vec<Job> {
            self.mine.lock().values().filter(|j| !j.info.status.is_finished()).cloned().collect()
        };
        while !unfinished().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.stopping.store(true, Relaxed);
        self.waiting.lock().clear();
        let limit = Instant::now() + Duration::from_secs(2);
        while self.running() > 0 && Instant::now() < limit {
            unfinished().iter().for_each(|j| self.recorder.abort(&j.info.id));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for mut job in unfinished() {
            // Keys to a storage are never saved, so nobody could do these later.
            if job.options.storage.is_some() {
                fail(&mut job, "the server stopped before the video was made");
                self.known.put(job.info.clone());
                let this = self.clone();
                tokio::spawn(async move { this.announce(&job).await });
            }
        }
    }
}

/// Counts a video for as long as it is being made.
struct Making<'a>(&'a AtomicUsize);

impl<'a> Making<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Relaxed);
        Self(count)
    }
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

fn event(id: String, event: WebhookKind, job: &Job, info: RecordingInfo) -> WebhookEvent {
    WebhookEvent {
        id,
        event,
        created_at: now_ms(),
        room: job.room.clone().unwrap_or_else(|| RoomInfo::gone(&info.room)),
        participant: None,
        track: None,
        recording: Some(info),
        webhook_url: None,
    }
}

fn fail(job: &mut Job, why: &str) {
    job.info.status = RecordingStatus::Failed;
    job.info.error = Some(format!("{why}. The raw recording is at {}", job.source));
    job.info.ended_at.get_or_insert_with(now_ms);
}
