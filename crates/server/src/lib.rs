//! The MeetKit server as a library, so it can also run inside another program or a test.

mod api;
mod compose;
mod config;
mod queue;
mod recordings;
mod signal;
mod webhook;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use meetkit_core::{Node, NodeConfig, Recorder};
use meetkit_recorder::RecorderService;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

pub use config::{Config, Keys, Role};

pub(crate) struct App {
    pub node: Node,
    pub config: Config,
    /// Set once shutdown begins, so load balancers and clients go elsewhere.
    pub stopping: AtomicBool,
    pub recorder: Option<Arc<RecorderService>>,
    pub composer: Option<Arc<compose::Composer>>,
    pub known: Arc<recordings::Known>,
    pub webhooks: webhook::Webhooks,
}

pub struct Server {
    pub address: SocketAddr,
    pub node: Node,
    app: Arc<App>,
    http: JoinHandle<()>,
    /// Whatever would go on forever.
    background: Vec<JoinHandle<()>>,
}

impl Server {
    pub async fn start(config: Config) -> anyhow::Result<Self> {
        let mut net = config.net.clone();
        if let Some(host) = &config.tcp_advertise_host {
            net.tcp_advertise = config::resolve(host).await?;
        }
        for host in &config.udp_advertise_hosts {
            net.udp_advertise.extend(config::resolve(host).await?);
        }

        let webhooks = webhook::start(&config)?;
        let recorder = match config.recorder.clone() {
            Some(c) => Some(Arc::new(RecorderService::new(c).map_err(anyhow::Error::msg)?)),
            None => None,
        };
        let known = Arc::new(recordings::Known::default());
        let composer = match &recorder {
            Some(r) => {
                let shared = config.redis_url.as_deref().map(queue::SharedQueue::open).transpose()?;
                let composes = config.role != Role::Rtc;
                let (r, w, limit) = (r.clone(), webhooks.clone(), config.compose_limit);
                Some(compose::Composer::new(r, w, known.clone(), shared, composes, limit))
            }
            None => None,
        };
        let (events, from_node) = tokio::sync::mpsc::unbounded_channel();
        let node = Node::start(NodeConfig {
            net,
            workers: config.workers,
            ice_servers: config.ice_servers(),
            auto_create: config.auto_create,
            events: Some(events),
            recorder: recorder.clone().map(|r| r as Arc<dyn Recorder>),
            ..Default::default()
        })
        .await?;

        let mut background = vec![];
        if let Some(host) = config.tcp_advertise_host.clone() {
            background.push(tokio::spawn(follow_address(node.clone(), host)));
        }

        let listener = TcpListener::bind(config.bind).await?;
        let address = listener.local_addr()?;
        let app = Arc::new(App {
            node: node.clone(),
            config,
            stopping: AtomicBool::new(false),
            recorder,
            composer: composer.clone(),
            known,
            webhooks,
        });
        background.push(tokio::spawn(recordings::watch(app.clone(), from_node)));
        if let (Some(composer), Some(recorder)) = (composer, app.recorder.clone()) {
            background.push(tokio::spawn(composer.clone().work()));
            if app.config.role != Role::Rtc {
                background.push(tokio::spawn(composer.share()));
            }
            if app.config.role != Role::Recorder {
                background.push(tokio::spawn(async move { recorder.keep_jobs().await }));
                background.push(tokio::spawn(recordings::recover(app.clone())));
            }
        }
        let router = api::router(app.clone());
        let http = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                tracing::error!("HTTP server failed: {e}");
            }
        });
        info!(%address, role = ?app.config.role, "MeetKit is ready");
        Ok(Self { address, node, app, http, background })
    }

    /// Refuse new joins, let recordings finish, make what videos there is time for, then stop.
    pub async fn stop(self, limit: Duration) {
        let deadline = Instant::now() + limit;
        self.app.stopping.store(true, Relaxed);
        let composer = self.app.composer.clone();
        let leave = async {
            if let Some(c) = &composer {
                c.leave().await;
            }
        };
        tokio::join!(self.node.shutdown(limit), leave);
        // A moment for the last events and close messages to leave.
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(c) = &composer {
            c.stop(deadline).await;
        }
        // Losing "your recording is ready" would orphan a file.
        self.app.webhooks.drain(Duration::from_secs(3)).await;
        self.background.iter().for_each(|t| t.abort());
        if let Some(r) = &self.app.recorder {
            r.release_jobs().await;
        }
        self.http.abort();
    }
}

/// Proxies such as Railway's can move to another address while we run.
async fn follow_address(node: Node, host: String) {
    let mut last = vec![];
    loop {
        match config::resolve(&host).await {
            Ok(addrs) if addrs != last => {
                node.set_tcp_advertise(addrs.clone());
                last = addrs;
            }
            Ok(_) => {}
            Err(e) => warn!("could not look up {host}: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}
