//! The jobs that several servers share, in Redis.
//!
//! A stream with one consumer group gives each job to one server only. While that server works on
//! it, it keeps saying so. When it goes silent, the job goes to another one.

use std::time::Duration;

use anyhow::{Context, Result};
use meetkit_protocol::RecordingInfo;
use meetkit_recorder::Job;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{FromRedisValue, Script, ScriptInvocation};

/// Also how old the progress of a video on another server can be.
pub const HEARTBEAT: Duration = Duration::from_secs(5);
/// A server silent for this long has lost its job.
const LOST_AFTER: Duration = Duration::from_secs(60);
/// How long the outcome of a recording can be asked for.
const REMEMBERED: Duration = Duration::from_secs(7 * 24 * 3_600);
const TIMEOUT: Duration = Duration::from_secs(5);

const JOBS: &str = "meetkit:jobs";
const GROUP: &str = "composers";

/// Adding a job twice makes no difference.
const ADD: &str = r"
if redis.call('HSETNX', KEYS[2], 'job', ARGV[2]) == 1 then
  redis.call('SET', KEYS[3], ARGV[3], 'EX', ARGV[4])
  redis.call('XADD', KEYS[1], '*', 'id', ARGV[1])
end
return 1";

/// Jobs whose server went silent come first.
const TAKE: &str = r"
local found
local cursor = '0-0'
repeat
  local r = redis.call('XAUTOCLAIM', KEYS[1], ARGV[1], ARGV[2], ARGV[3], cursor, 'COUNT', 1)
  cursor = r[1]
  found = r[2][1]
until found or cursor == '0-0'
if not found then
  local r = redis.call('XREADGROUP', 'GROUP', ARGV[1], ARGV[2], 'COUNT', 1, 'STREAMS', KEYS[1], '>')
  found = r and r[1][2][1]
end
if not found then return false end
local key = 'meetkit:job:' .. found[2][2]
local job = redis.call('HGET', key, 'job')
if not job then
  redis.call('XACK', KEYS[1], ARGV[1], found[1])
  redis.call('XDEL', KEYS[1], found[1])
  return false
end
return {found[1], job, redis.call('HINCRBY', key, 'attempts', 1)}";

/// Put in front of what only the server that has the job may do. Whatever follows runs if it does.
const IF_MINE: &str = r"
local p = redis.pcall('XPENDING', KEYS[1], ARGV[1], ARGV[3], ARGV[3], 1)
local pending = not p.err and p[1]
if pending and pending[2] ~= ARGV[2] then return 0 end
-- If Redis lost its data, nobody else can have the job either.
if not pending and redis.call('EXISTS', KEYS[2], KEYS[3]) > 0 then return 0 end
";

const BEAT: &str = r"
if pending then
  redis.call('XCLAIM', KEYS[1], ARGV[1], ARGV[2], 0, ARGV[3], 'JUSTID')
  redis.call('SET', KEYS[3], ARGV[4], 'EX', ARGV[5])
end
return 1";

const STORE: &str = r"
if pending then redis.call('HSET', KEYS[2], 'job', ARGV[6]) end
redis.call('SET', KEYS[3], ARGV[4], 'EX', ARGV[5])
return 1";

const DONE: &str = r"
if pending then
  redis.call('XACK', KEYS[1], ARGV[1], ARGV[3])
  redis.call('XDEL', KEYS[1], ARGV[3])
  redis.call('DEL', KEYS[2])
end
return 1";

/// Giving a job back isn't an attempt.
const RELEASE: &str = r"
if pending then
  redis.call('SET', KEYS[3], ARGV[5], 'EX', ARGV[6])
  redis.call('HINCRBY', KEYS[2], 'attempts', -1)
  redis.call('XADD', KEYS[1], '*', 'id', ARGV[4])
  redis.call('XACK', KEYS[1], ARGV[1], ARGV[3])
  redis.call('XDEL', KEYS[1], ARGV[3])
end
return 1";

fn job_key(id: &str) -> String {
    format!("meetkit:job:{id}")
}

fn status_key(id: &str) -> String {
    format!("meetkit:recording:{id}")
}

fn json(v: &impl serde::Serialize) -> String {
    serde_json::to_string(v).expect("jobs serialise")
}

/// Proof of having taken a job.
pub struct Ticket {
    entry: String,
    id: String,
}

struct Scripts {
    add: Script,
    take: Script,
    beat: Script,
    store: Script,
    done: Script,
    release: Script,
}

pub struct SharedQueue {
    redis: ConnectionManager,
    /// Tells this server from the others.
    me: String,
    scripts: Scripts,
}

impl SharedQueue {
    /// Doesn't wait for Redis. It may come up later than we do.
    pub fn open(url: &str) -> Result<Self> {
        let client = redis::Client::open(url).context("MEETKIT_REDIS_URL")?;
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(TIMEOUT))
            .set_response_timeout(Some(TIMEOUT))
            .set_number_of_retries(1);
        let mine = |then: &str| Script::new(&format!("{IF_MINE}{then}"));
        Ok(Self {
            redis: ConnectionManager::new_lazy_with_config(client, config).context("MEETKIT_REDIS_URL")?,
            me: meetkit_core::new_id("RC"),
            scripts: Scripts {
                add: Script::new(ADD),
                take: Script::new(TAKE),
                beat: mine(BEAT),
                store: mine(STORE),
                done: mine(DONE),
                release: mine(RELEASE),
            },
        })
    }

    async fn run<T: FromRedisValue>(&self, script: &ScriptInvocation<'_>) -> Result<T, String> {
        let mut redis = self.redis.clone();
        let answer = tokio::time::timeout(2 * TIMEOUT, script.invoke_async(&mut redis)).await;
        answer.map_err(|_| "Redis doesn't answer".to_owned())?.map_err(|e| format!("Redis: {e}"))
    }

    async fn ask<T: FromRedisValue>(&self, command: &redis::Cmd) -> Result<T, String> {
        let mut redis = self.redis.clone();
        let answer = tokio::time::timeout(2 * TIMEOUT, command.query_async(&mut redis)).await;
        answer.map_err(|_| "Redis doesn't answer".to_owned())?.map_err(|e| format!("Redis: {e}"))
    }

    fn mine<'a>(&self, script: &'a Script, t: &Ticket) -> ScriptInvocation<'a> {
        let mut s = script.key(JOBS);
        s.key(job_key(&t.id)).key(status_key(&t.id)).arg(GROUP).arg(&self.me).arg(&t.entry);
        s
    }

    pub async fn add(&self, job: &Job) -> Result<(), String> {
        let id = &job.info.id;
        let mut s = self.scripts.add.key(JOBS);
        s.key(job_key(id)).key(status_key(id));
        s.arg(id).arg(json(job)).arg(json(&job.info)).arg(REMEMBERED.as_secs());
        self.run::<i64>(&s).await.map(drop)
    }

    /// The next job, if there is one.
    pub async fn take(&self) -> Result<Option<(Ticket, Job)>, String> {
        let mut s = self.scripts.take.key(JOBS);
        s.arg(GROUP).arg(&self.me).arg(LOST_AFTER.as_millis() as u64);
        let found = match self.run::<Option<(String, String, u32)>>(&s).await {
            Err(e) if e.contains("NOGROUP") => {
                let mut create = redis::cmd("XGROUP");
                create.arg("CREATE").arg(JOBS).arg(GROUP).arg("0").arg("MKSTREAM");
                match self.ask::<()>(&create).await {
                    Err(e) if !e.contains("BUSYGROUP") => return Err(e),
                    _ => self.run(&s).await?,
                }
            }
            other => other?,
        };
        let Some((entry, job, attempts)) = found else { return Ok(None) };
        let mut job: Job = serde_json::from_str(&job).map_err(|e| {
            // It stays, and goes to a server that understands it.
            format!("a job can't be read, so another version of MeetKit may have made it: {e}")
        })?;
        job.attempts = attempts;
        Ok(Some((Ticket { entry, id: job.info.id.clone() }, job)))
    }

    /// Say that we are still at it. False if someone else has the job now.
    pub async fn beat(&self, t: &Ticket, info: &RecordingInfo) -> Result<bool, String> {
        let mut s = self.mine(&self.scripts.beat, t);
        self.run(s.arg(json(info)).arg(REMEMBERED.as_secs())).await
    }

    /// Keep the outcome. False if someone else has the job now.
    pub async fn store(&self, t: &Ticket, job: &Job) -> Result<bool, String> {
        let mut s = self.mine(&self.scripts.store, t);
        self.run(s.arg(json(&job.info)).arg(REMEMBERED.as_secs()).arg(json(job))).await
    }

    /// Remove the job, and with it any keys to a storage.
    pub async fn done(&self, t: &Ticket) -> Result<bool, String> {
        self.run(&self.mine(&self.scripts.done, t)).await
    }

    /// Let someone else do it.
    pub async fn release(&self, t: &Ticket, info: &RecordingInfo) -> Result<bool, String> {
        let mut s = self.mine(&self.scripts.release, t);
        self.run(s.arg(&t.id).arg(json(info)).arg(REMEMBERED.as_secs())).await
    }

    /// What is known of the jobs that aren't done yet, the oldest first.
    pub async fn list(&self) -> Result<Vec<RecordingInfo>, String> {
        const LIST: &str = r"
local out = {}
for _, entry in ipairs(redis.call('XRANGE', KEYS[1], '-', '+', 'COUNT', 1000)) do
  out[#out + 1] = redis.call('GET', 'meetkit:recording:' .. entry[2][2]) or nil
end
return out";
        let found: Vec<String> = self.run(&Script::new(LIST).key(JOBS)).await?;
        Ok(found.iter().filter_map(|s| serde_json::from_str(s).ok()).collect())
    }

    pub async fn status(&self, id: &str) -> Result<Option<RecordingInfo>, String> {
        let found: Option<String> = self.ask(redis::cmd("GET").arg(status_key(id))).await?;
        Ok(found.and_then(|s| serde_json::from_str(&s).ok()))
    }

    /// How many jobs nobody has taken yet.
    pub async fn waiting(&self) -> Result<u64, String> {
        const WAITING: &str = r"
local p = redis.pcall('XPENDING', KEYS[1], ARGV[1])
return redis.call('XLEN', KEYS[1]) - (p.err and 0 or p[1])";
        self.run(Script::new(WAITING).key(JOBS).arg(GROUP)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn addresses() {
        assert!(SharedQueue::open("http://localhost").is_err());
        // Encrypted connections find their certificates and get as far as saying hello.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("rediss://:secret@{}", listener.local_addr().unwrap());
        let queue = SharedQueue::open(&url).unwrap();
        let hello = async {
            let mut byte = [0];
            use tokio::io::AsyncReadExt;
            let (mut c, _) = listener.accept().await.unwrap();
            c.read_exact(&mut byte).await.unwrap();
            byte[0]
        };
        let (first, answer) = tokio::join!(hello, queue.status("x"));
        // The type of a TLS handshake record.
        assert_eq!(first, 0x16);
        assert!(!answer.unwrap_err().contains("secret"));
    }
}
