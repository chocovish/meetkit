//! Delivers events to your backend.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use meetkit_protocol::{Claims, WebhookEvent, WebhookKind, sign_token};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::warn;

use crate::Config;
use crate::signal::now_secs;

/// Seconds to wait before each retry.
const RETRIES: [u64; 4] = [1, 2, 4, 8];
/// Losing "your recording is ready" would orphan a file, so keep trying for longer.
const RECORDING_RETRIES: [u64; 9] = [1, 2, 4, 8, 15, 30, 60, 120, 300];

struct Sender {
    client: reqwest::Client,
    key: String,
    secret: String,
}

/// Accepts events for delivery to every configured address.
#[derive(Clone, Default)]
pub struct Webhooks {
    queues: Vec<mpsc::UnboundedSender<Arc<WebhookEvent>>>,
    pending: Arc<AtomicUsize>,
}

impl Webhooks {
    pub fn send(&self, e: Arc<WebhookEvent>) {
        for q in &self.queues {
            self.pending.fetch_add(1, Relaxed);
            let _ = q.send(e.clone());
        }
    }

    /// Wait until everything has been delivered or given up on.
    pub async fn drain(&self, limit: Duration) {
        let _ = tokio::time::timeout(limit, async {
            while self.pending.load(Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
}

pub fn start(config: &Config) -> Result<Webhooks> {
    if config.webhook_urls.is_empty() {
        return Ok(Webhooks::default());
    }
    let pending = Arc::new(AtomicUsize::new(0));
    let (key, secret) = config.keys.first().context("webhooks need an API key to sign with")?;
    let sender = Arc::new(Sender {
        client: reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?,
        key: key.into(),
        secret: secret.into(),
    });
    let mut queues = vec![];
    for url in config.webhook_urls.clone() {
        let (queue, mut events) = mpsc::unbounded_channel::<Arc<WebhookEvent>>();
        queues.push(queue);
        let (sender, pending) = (sender.clone(), pending.clone());
        // One queue per address keeps events in order and stops one slow receiver from delaying
        // the others.
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                if sender.attempt(&url, &e).await.is_err() {
                    if e.event == WebhookKind::RecordingEnded {
                        let (sender, url, pending) = (sender.clone(), url.clone(), pending.clone());
                        tokio::spawn(async move {
                            sender.retry(&url, &e, &RECORDING_RETRIES).await;
                            pending.fetch_sub(1, Relaxed);
                        });
                        continue;
                    }
                    sender.retry(&url, &e, &RETRIES).await;
                }
                pending.fetch_sub(1, Relaxed);
            }
        });
    }
    Ok(Webhooks { queues, pending })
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
