//! Delivers events to your backend.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use meetkit_protocol::{Claims, WebhookEvent, WebhookKind, sign_token};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::warn;

use crate::Config;
use crate::signal::now_secs;

/// Seconds to wait before each retry.
const RETRIES: [u64; 4] = [1, 2, 4, 8];
/// Losing "your recording is ready" would orphan a file, so keep trying for longer.
const RECORDING_RETRIES: [u64; 9] = [1, 2, 4, 8, 15, 30, 60, 120, 300];

/// How long an address keeps its queue after the last event.
const IDLE: Duration = Duration::from_secs(300);

/// The second part is dropped once the event has been delivered or given up on.
type Item = (Arc<WebhookEvent>, Option<mpsc::Sender<()>>);

struct Sender {
    client: reqwest::Client,
    key: String,
    secret: String,
}

/// Accepts events for delivery to the address they name, or else to every configured one.
#[derive(Clone)]
pub struct Webhooks(Arc<Inner>);

struct Inner {
    configured: Vec<String>,
    sender: Sender,
    /// One queue per address keeps events in order and stops one slow receiver from delaying
    /// the others.
    queues: Mutex<HashMap<String, mpsc::UnboundedSender<Item>>>,
    pending: AtomicUsize,
}

impl Webhooks {
    /// Where events go that name no address.
    pub fn configured(&self) -> &[String] {
        &self.0.configured
    }

    pub fn send(&self, e: Arc<WebhookEvent>) {
        let to = e.webhook_url.as_ref().map_or(self.configured(), std::slice::from_ref);
        self.queue(&e, to, None);
    }

    pub fn send_to(&self, e: WebhookEvent, to: &[String]) {
        self.queue(&Arc::new(e), to, None);
    }

    /// Send to these addresses, and wait until it has arrived everywhere or is given up on.
    pub async fn deliver(&self, e: WebhookEvent, to: &[String]) {
        let (sent, mut done) = mpsc::channel(1);
        self.queue(&Arc::new(e), to, Some(sent));
        done.recv().await;
    }

    fn queue(&self, e: &Arc<WebhookEvent>, to: &[String], sent: Option<mpsc::Sender<()>>) {
        let mut queues = self.0.queues.lock();
        for url in to {
            self.0.pending.fetch_add(1, Relaxed);
            let queue = queues.entry(url.clone()).or_insert_with(|| {
                let (queue, events) = mpsc::unbounded_channel();
                tokio::spawn(deliver(self.0.clone(), url.clone(), events));
                queue
            });
            let _ = queue.send((e.clone(), sent.clone()));
        }
    }

    /// Wait until everything has been delivered or given up on.
    pub async fn drain(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, async {
            while self.0.pending.load(Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
}

pub fn start(config: &Config) -> Result<Webhooks> {
    let (key, secret) = config.keys.first().context("webhooks need an API key to sign with")?;
    let sender = Sender {
        client: reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?,
        key: key.into(),
        secret: secret.into(),
    };
    Ok(Webhooks(Arc::new(Inner {
        configured: config.webhook_urls.clone(),
        sender,
        queues: Default::default(),
        pending: Default::default(),
    })))
}

/// Sends the events for one address, until there have been none for a while.
async fn deliver(all: Arc<Inner>, url: String, mut events: mpsc::UnboundedReceiver<Item>) {
    loop {
        let Ok(next) = tokio::time::timeout(IDLE, events.recv()).await else {
            let mut queues = all.queues.lock();
            // Events are added under the same lock, so none can slip in now.
            if events.is_empty() {
                queues.remove(&url);
                return;
            }
            continue;
        };
        let Some((e, sent)) = next else { return };
        if all.sender.attempt(&url, &e).await.is_err() {
            if e.event == WebhookKind::RecordingEnded {
                let (all, url) = (all.clone(), url.clone());
                tokio::spawn(async move {
                    all.sender.retry(&url, &e, &RECORDING_RETRIES).await;
                    all.pending.fetch_sub(1, Relaxed);
                    drop(sent);
                });
                continue;
            }
            // The next one says more, and nothing should wait for this one.
            if e.event != WebhookKind::RecordingComposing {
                all.sender.retry(&url, &e, &RETRIES).await;
            }
        }
        all.pending.fetch_sub(1, Relaxed);
    }
}

impl Sender {
    async fn retry(&self, url: &str, e: &WebhookEvent, waits: &[u64]) {
        for wait in waits {
            tokio::time::sleep(Duration::from_secs(*wait)).await;
            if self.attempt(url, e).await.is_ok() {
                return;
            }
        }
        warn!(event = ?e.event, id = e.id, "webhook given up on after {} attempts", waits.len() + 1);
    }

    async fn attempt(&self, url: &str, e: &WebhookEvent) -> Result<(), ()> {
        let body = serde_json::to_vec(e).expect("events serialise");
        let claims = Claims {
            iss: self.key.clone(),
            exp: now_secs() + 300,
            sha256: Some(STANDARD.encode(Sha256::digest(&body))),
            ..Default::default()
        };
        let sent = self
            .client
            .post(url)
            .header("authorization", sign_token(&claims, &self.secret))
            .header("content-type", "application/webhook+json")
            .body(body)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => {
                warn!(event = ?e.event, status = %r.status(), "webhook refused");
                Err(())
            }
            Err(error) => {
                warn!(event = ?e.event, "webhook failed: {}", error.without_url());
                Err(())
            }
        }
    }
}
