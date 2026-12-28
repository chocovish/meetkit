//! The participant's WebSocket.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket};
use meetkit_core::{JoinOptions, SignalOut};
use meetkit_protocol::*;
use tokio::sync::mpsc;
use tracing::debug;

use crate::App;

const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Clients ping every 15 seconds.
const IDLE_TIMEOUT: Duration = Duration::from_secs(40);
/// Messages waiting for a slow client before it is disconnected.
const QUEUE: usize = 512;

pub async fn serve(app: Arc<App>, mut ws: WebSocket) {
    let (tx, mut rx) = mpsc::channel(QUEUE);
    let session = match join(&app, &mut ws, tx).await {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(reason) => {
            debug!(?reason, "join refused");
            let m = ServerMessage::Disconnected { reason, message: None };
            let text = serde_json::to_string(&m).expect("messages serialise");
            let _ = ws.send(Message::Text(text.into())).await;
            let _ = ws.send(Message::Close(None)).await;
            return;
        }
    };

    let mut idle = Box::pin(tokio::time::sleep(IDLE_TIMEOUT));
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(SignalOut::Text(t)) => {
                    if ws.send(Message::Text((&*t).into())).await.is_err() {
                        break;
                    }
                }
                Some(SignalOut::Close) | None => {
                    let _ = ws.send(Message::Close(None)).await;
                    break;
                }
            },
            m = ws.recv() => {
                idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                match m {
                    Some(Ok(Message::Text(t))) => match serde_json::from_str(&t) {
                        Ok(envelope) => session.send(envelope),
                        // Newer clients may know messages we don't.
                        Err(e) => debug!("ignoring a message: {e}"),
                    },
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            _ = &mut idle => break,
        }
    }
    session.signal_lost();
}

/// `None` when the client went away before joining.
async fn join(
    app: &App,
    ws: &mut WebSocket,
    signal: mpsc::Sender<SignalOut>,
) -> Result<Option<meetkit_core::Session>, DisconnectReason> {
    let first = tokio::time::timeout(JOIN_TIMEOUT, async {
        loop {
            match ws.recv().await {
                Some(Ok(Message::Text(t))) => return Some(t),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    });
    let Ok(Some(text)) = first.await else { return Ok(None) };
    let envelope: ClientEnvelope =
        serde_json::from_str(&text).map_err(|_| DisconnectReason::UnsupportedProtocol)?;
    let ClientMessage::Join { token, protocol, resume, auto_subscribe, delivery } = envelope.message else {
        return Err(DisconnectReason::UnsupportedProtocol);
    };
    if protocol != PROTOCOL_VERSION {
        return Err(DisconnectReason::UnsupportedProtocol);
    }
    let verify = |now| verify_token(&token, now, |k| app.config.keys.secret(k));
    // Someone whose token ran out during a long meeting can still resume that session.
    let (claims, resume_only) = match verify(now_secs()) {
        Err(TokenError::Expired) if resume.is_some() => (verify(0), true),
        other => (other, false),
    };
    let claims = claims.map_err(|_| DisconnectReason::InvalidToken)?;
    let room = match &claims.grants.room {
        Some(r) if claims.grants.room_join && claims.sha256.is_none() => r.clone(),
        _ => return Err(DisconnectReason::InvalidToken),
    };
    if app.stopping.load(Relaxed) {
        return Err(DisconnectReason::ServerShutdown);
    }
    let options = JoinOptions { resume, resume_only, auto_subscribe, delivery };
    app.node.join(&room, claims, options, signal).await.map(Some)
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
