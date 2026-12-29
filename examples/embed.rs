//! MeetKit inside your own Rust program: one process serves your routes and the meetings.
//!
//!     cargo run --example embed
//!
//! Then `curl http://127.0.0.1:3000/token/alice` for a token to join with, and
//! `curl http://127.0.0.1:3000/people` to see who is in.

use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use meetkit_core::protocol::{Claims, Grants, ParticipantInfo, RoomConfig, sign_token};
use meetkit_core::{Node, new_id};
use meetkit_server::{Config, Server};

const ROOM: &str = "standup";

#[derive(Clone)]
struct Backend {
    node: Node,
    secret: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    // Only this program signs and checks tokens, so a new secret at every start will do.
    let secret = new_id("secret") + &new_id("secret");
    // The names are those in docs/configuration.md. Read them from wherever your settings live.
    let config = Config::from_env(
        |name| match name {
            "MEETKIT_KEYS" => Some(format!("embed:{secret}")),
            "MEETKIT_RECORDING_DIR" => Some("recordings".into()),
            _ => std::env::var(name).ok(),
        },
        false,
    )?;
    let meetkit = Server::start(config).await?;
    let room = RoomConfig { max_participants: 20, empty_timeout: 3_600, ..Default::default() };
    meetkit.node.create_room(ROOM, room).await?;

    let app = Router::new()
        .route("/token/{name}", get(token))
        .route("/people", get(people))
        .with_state(Backend { node: meetkit.node.clone(), secret });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    println!("your app: http://127.0.0.1:3000   MeetKit: http://{}", meetkit.address);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    // Lets recordings finish.
    meetkit.stop(Duration::from_secs(25)).await;
    Ok(())
}

/// Your own login check belongs here.
async fn token(State(app): State<Backend>, Path(name): Path<String>) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let claims = Claims {
        iss: "embed".into(),
        sub: name.clone(),
        name: Some(name),
        exp: now.as_secs() + 3_600,
        grants: Grants { room: Some(ROOM.into()), room_join: true, ..Default::default() },
        ..Default::default()
    };
    sign_token(&claims, &app.secret)
}

/// No HTTP request to MeetKit needed: ask the engine directly.
async fn people(State(app): State<Backend>) -> Json<Vec<ParticipantInfo>> {
    let people = match app.node.room(ROOM) {
        Ok(room) => room.participants().await.unwrap_or_default(),
        Err(_) => vec![],
    };
    Json(people)
}
