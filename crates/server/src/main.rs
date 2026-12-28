use std::time::Duration;

use meetkit_server::{Config, Server};
use tracing_subscriber::EnvFilter;

const HELP: &str = "\
MeetKit server. Settings come from environment variables; see docs/configuration.md.

  meetkit-server         start, needs MEETKIT_KEYS
  meetkit-server --dev   start for local development with the key `devkey` and secret `secret`
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dev = args.iter().any(|a| a == "--dev");
    if args.iter().any(|a| a != "--dev") {
        print!("{HELP}");
        return Ok(());
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,str0m=warn,is=warn".into());
    let log = tracing_subscriber::fmt().with_env_filter(filter);
    if std::env::var("MEETKIT_LOG_FORMAT").is_ok_and(|f| f == "json") {
        log.json().init();
    } else {
        log.init();
    }

    let config = Config::from_env(|k| std::env::var(k).ok(), dev)?;
    if dev {
        tracing::warn!("development mode: anyone who knows the default secret can join");
    }
    let server = Server::start(config).await?;
    stop_signal().await;
    tracing::info!("stopping: finishing recordings and telling clients to reconnect");
    // Hosts commonly allow 30 seconds before they kill the process.
    server.stop(Duration::from_secs(25)).await;
    Ok(())
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("signal handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
