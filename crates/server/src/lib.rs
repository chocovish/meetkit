//! The MeetKit server as a library, so it can also run inside another program or a test.

mod api;
mod config;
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
use tracing::{info, warn};

pub use config::{Config, Keys};

pub(crate) struct App {
    pub node: Node,
    pub config: Config,
    /// Set once shutdown begins, so load balancers and clients go elsewhere.
    pub stopping: AtomicBool,
    pub recorder: Option<Arc<RecorderService>>,
    pub finished: recordings::Finished,
    pub webhooks: webhook::Webhooks,
}

pub struct Server {
    pub address: SocketAddr,
    pub node: Node,
    app: Arc<App>,
    http: tokio::task::JoinHandle<()>,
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

        if let Some(host) = config.tcp_advertise_host.clone() {
            tokio::spawn(follow_address(node.clone(), host));
        }

        let listener = TcpListener::bind(config.bind).await?;
        let address = listener.local_addr()?;
        let app = Arc::new(App {
            node: node.clone(),
            config,
            stopping: AtomicBool::new(false),
            recorder,
            finished: Default::default(),
            webhooks,
        });
        tokio::spawn(recordings::watch(app.clone(), from_node));
        tokio::spawn(recordings::recover(app.clone()));
        let router = api::router(app.clone());
        let http = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                tracing::error!("HTTP server failed: {e}");
            }
        });
        info!(%address, "MeetKit is ready");
        Ok(Self { address, node, app, http })
    }

    /// Refuse new joins, let recordings finish, then stop.
    pub async fn stop(self, limit: Duration) {
        self.app.stopping.store(true, Relaxed);
        self.node.shutdown(limit).await;
        // A moment for the last events and close messages to leave.
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Losing "your recording is ready" would orphan a file.
        self.app.webhooks.drain(Duration::from_secs(3)).await;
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
