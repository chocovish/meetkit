//! The whole server, used the way a backend and its browsers would.

use std::sync::Arc;
use std::time::Duration;

use axum::routing::post;
use meetkit_bot::media::{Clip, Colour, Tone};
use meetkit_bot::{Bot, Options, Publish, Signal};
use meetkit_protocol::*;
use meetkit_server::{Config, Server};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::mpsc;

const SECRET: &str = "a-secret-that-is-long-enough-to-be-accepted";

async fn start(extra: &[(&str, &str)]) -> Server {
    let tcp = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    // Asked for separately: Windows reserves different ranges for UDP.
    let udp = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut vars = vec![
        ("MEETKIT_KEYS".to_string(), format!("key:{SECRET}")),
        ("MEETKIT_BIND_IP".into(), "127.0.0.1".into()),
        ("PORT".into(), tcp().to_string()),
        ("MEETKIT_TCP_PORT".into(), tcp().to_string()),
        ("MEETKIT_UDP_PORT".into(), udp().to_string()),
    ];
    vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let get = |k: &str| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    Server::start(Config::from_env(get, false).unwrap()).await.unwrap()
}

fn token(identity: &str, grants: Grants) -> String {
    let exp = now_ms() / 1_000 + 600;
    let claims = Claims { iss: "key".into(), sub: identity.into(), exp, grants, ..Default::default() };
    sign_token(&claims, SECRET)
}

fn admin() -> String {
    token(
        "",
        Grants {
            room_create: true,
            room_list: true,
            room_admin: true,
            room_record: true,
            ..Default::default()
        },
    )
}

async fn join(s: &Server, room: &str, identity: &str, publish: Vec<Publish>) -> Bot {
    let g = Grants { room: Some(room.into()), room_join: true, ..Default::default() };
    join_with(s, identity, token(identity, g), publish).await
}

async fn join_with(s: &Server, identity: &str, token: String, publish: Vec<Publish>) -> Bot {
    resume_with(s, identity, token, None, publish).await
}

async fn resume_with(
    s: &Server,
    identity: &str,
    token: String,
    resume: Option<String>,
    publish: Vec<Publish>,
) -> Bot {
    let signal = Signal::connect(&format!("ws://{}/rtc", s.address)).await.unwrap();
    let bot = Bot::start(identity, signal, Options { publish, decode: true, ..Default::default() });
    bot.send(ClientMessage::Join {
        token,
        protocol: PROTOCOL_VERSION,
        resume,
        auto_subscribe: AutoSubscribe::All,
        delivery: Default::default(),
    });
    bot
}

struct Api {
    base: String,
    token: String,
}

impl Api {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let method = method.parse().unwrap();
        let mut r =
            reqwest::Client::new().request(method, format!("{}{path}", self.base)).bearer_auth(&self.token);
        if let Some(b) = body {
            r = r.header("content-type", "application/json").body(b.to_string());
        }
        let r = r.send().await.unwrap();
        let status = r.status().as_u16();
        assert_eq!(r.headers()["cache-control"], "no-store", "a CDN may keep {path}");
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
}

/// An address that receives webhooks. It fails once, to see a retry.
async fn receiver() -> (String, mpsc::UnboundedReceiver<(String, axum::body::Bytes)>) {
    let (tx, hooks) = mpsc::unbounded_channel();
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook = post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| async move {
        if !failed.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return axum::http::StatusCode::BAD_GATEWAY;
        }
        let auth = headers["authorization"].to_str().unwrap().to_owned();
        let _ = tx.send((auth, body));
        axum::http::StatusCode::OK
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().route("/hook", hook)).await.unwrap();
    });
    (url, hooks)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_runs_a_meeting() {
    let (url, mut hooks) = receiver().await;
    let s = start(&[("MEETKIT_WEBHOOK_URLS", &url)]).await;
    let api = Api { base: format!("http://{}", s.address), token: admin() };

    let config = json!({ "name": "standup", "config": { "maxParticipants": 10, "metadata": "m" } });
    let (status, room) = api.call("POST", "/v1/rooms", Some(config.clone())).await;
    assert_eq!((status, room["name"].as_str()), (200, Some("standup")));
    assert_eq!(api.call("POST", "/v1/rooms", Some(config)).await.0, 409);
    let typo = json!({ "name": "x", "config": { "maxParticipant": 10 } });
    assert_eq!(api.call("POST", "/v1/rooms", Some(typo)).await.0, 400);

    let clip = Arc::new(Clip::colour(320, 180, Colour::RED, false, false));
    let ann = join(
        &s,
        "standup",
        "ann",
        vec![
            Publish::Video { source: TrackSource::Camera, layers: vec![clip] },
            Publish::Audio { source: TrackSource::Microphone, tone: Tone::steady(300.0) },
        ],
    )
    .await;
    let bob = join(&s, "standup", "bob", vec![]).await;
    bob.wait("ann's picture", |s| s.from("ann", TrackSource::Camera)?.picture).await.unwrap();

    let (_, people) = api.call("GET", "/v1/rooms/standup/participants", None).await;
    let names: Vec<_> = people.as_array().unwrap().iter().map(|p| p["identity"].clone()).collect();
    assert_eq!(names, ["ann", "bob"]);
    let (_, one) = api.call("GET", "/v1/rooms/standup/participants/ann", None).await;
    assert_eq!(one["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(api.call("GET", "/v1/rooms/standup/participants/eve", None).await.0, 404);

    let mute = json!({ "type": "mute", "identity": "ann", "source": "microphone" });
    assert_eq!(api.call("POST", "/v1/rooms/standup/actions", Some(mute)).await.0, 200);
    ann.wait("the mute", |s| (s.count(|m| matches!(m, ServerMessage::ForceMuted { .. })) == 1).then_some(()))
        .await
        .unwrap();
    let data = json!({ "topic": "note", "payload": "aGk=", "to": ["bob"] });
    assert_eq!(api.call("POST", "/v1/rooms/standup/data", Some(data)).await.0, 204);
    bob.wait("the data", |s| {
        s.messages.iter().find_map(|m| match m {
            ServerMessage::Data { from: None, payload, .. } => Some(payload.clone()),
            _ => None,
        })
    })
    .await
    .unwrap();

    assert_eq!(api.call("DELETE", "/v1/rooms/standup", None).await.0, 204);
    let why = ann.wait("the end", |s| s.disconnected).await.unwrap();
    assert_eq!(why, DisconnectReason::RoomEnded);
    assert_eq!(api.call("GET", "/v1/rooms/standup", None).await.0, 404);

    let mut kinds = vec![];
    while kinds.last() != Some(&WebhookKind::RoomFinished) {
        let next = tokio::time::timeout(Duration::from_secs(5), hooks.recv()).await;
        let (auth, body) = next.expect("another webhook").unwrap();
        let claims = verify_token(&auth, now_ms() / 1_000, |_| Some(SECRET)).unwrap();
        use base64::Engine;
        let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&body));
        assert_eq!(claims.sha256.as_deref(), Some(hash.as_str()));
        kinds.push(serde_json::from_slice::<WebhookEvent>(&body).unwrap().event);
    }
    use WebhookKind::*;
    // The first event arrives despite the failure, and in order.
    assert_eq!(kinds[..2], [RoomStarted, ParticipantJoined]);
    assert_eq!(kinds.iter().filter(|k| **k == ParticipantLeft).count(), 2, "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_enforced() {
    let s = start(&[("MEETKIT_METRICS_TOKEN", "m")]).await;
    let base = format!("http://{}", s.address);
    let reason = |token: String| {
        let s = &s;
        async move {
            let b = join_with(s, "x", token, vec![]).await;
            b.wait("a refusal", |s| s.disconnected).await.unwrap()
        }
    };
    let room = |join| Grants { room: Some("a".into()), room_join: join, ..Default::default() };
    assert_eq!(reason("junk".into()).await, DisconnectReason::InvalidToken);
    assert_eq!(reason(token("x", room(false))).await, DisconnectReason::InvalidToken);
    let no_room = Grants { room_join: true, ..Default::default() };
    assert_eq!(reason(token("x", no_room)).await, DisconnectReason::InvalidToken);
    let expired =
        Claims { iss: "key".into(), sub: "x".into(), exp: 1, grants: room(true), ..Default::default() };
    assert_eq!(reason(sign_token(&expired, SECRET)).await, DisconnectReason::InvalidToken);

    // An expired token can't start a session, but can resume one.
    let ann = join(&s, "a", "x", vec![]).await;
    let secret = ann.wait("joined", |s| s.joined.clone()).await.unwrap().resume_token;
    ann.stop();
    let old = sign_token(&expired, SECRET);
    let back = resume_with(&s, "x", old.clone(), Some(secret), vec![]).await;
    assert!(back.wait("joined", |s| s.joined.clone()).await.unwrap().resumed);
    let guess = resume_with(&s, "x", old, Some("RT_guess".into()), vec![]).await;
    let why = guess.wait("a refusal", |s| s.disconnected).await.unwrap();
    assert_eq!(why, DisconnectReason::InvalidToken);
    back.send(ClientMessage::Leave);
    back.wait("goodbye", |s| s.disconnected).await.unwrap();

    // An ordinary participant's token can't use the API.
    let api = Api { base: base.clone(), token: token("x", room(true)) };
    assert_eq!(api.call("GET", "/v1/rooms", None).await.0, 403);
    assert_eq!(api.call("DELETE", "/v1/rooms/a", None).await.0, 403);
    // A moderator's token only works on its own room.
    let own = Grants { room: Some("a".into()), room_admin: true, ..Default::default() };
    let api = Api { base: base.clone(), token: token("x", own) };
    assert_eq!(api.call("GET", "/v1/rooms/b", None).await.0, 403);
    assert_eq!(api.call("GET", "/v1/rooms/a", None).await.0, 200);
    let record = json!({ "type": "startRecording", "options": {} });
    assert_eq!(api.call("POST", "/v1/rooms/a/actions", Some(record)).await.0, 403);
    let api = Api { base: base.clone(), token: String::new() };
    assert_eq!(api.call("GET", "/v1/rooms", None).await.0, 401);

    let get = |t: &str| reqwest::Client::new().get(format!("{base}/metrics")).bearer_auth(t).send();
    assert_eq!(get("wrong").await.unwrap().status(), 401);
    assert!(get("m").await.unwrap().text().await.unwrap().contains("meetkit_rooms 1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_tells_clients_to_reconnect() {
    let s = start(&[]).await;
    let ann = join(&s, "r", "ann", vec![]).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    s.stop(Duration::from_secs(5)).await;
    let why = ann.wait("the notice", |s| s.disconnected).await.unwrap();
    assert_eq!(why, DisconnectReason::ServerShutdown);
}

#[tokio::test(flavor = "multi_thread")]
async fn webhooks_go_where_each_request_says() {
    use WebhookKind::*;
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("server-webhooks");
    let _ = std::fs::remove_dir_all(&dir);
    let ((usual, mut at_usual), (rooms, mut at_rooms), (own, mut at_own)) =
        tokio::join!(receiver(), receiver(), receiver());
    let vars = [("MEETKIT_WEBHOOK_URLS", usual.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let api = Api { base: format!("http://{}", s.address), token: admin() };

    let bad = json!({ "name": "r", "config": { "webhookUrl": "file:///etc/passwd" } });
    assert_eq!(api.call("POST", "/v1/rooms", Some(bad)).await.0, 422);
    let config = json!({ "name": "r", "config": { "webhookUrl": rooms } });
    let (status, info) = api.call("POST", "/v1/rooms", Some(config)).await;
    assert_eq!(status, 200, "{info}");
    let g = Grants { room: Some("r".into()), room_join: true, room_record: true, ..Default::default() };
    let ann = join_with(&s, "ann", token("ann", g), vec![]).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();

    let options = RecordingOptions { webhook_url: Some(own.clone()), ..Default::default() };
    let refused = ann.moderate(ModerationAction::StartRecording { options }).await;
    let refused = refused.expect_err("a browser chose where events go").to_string();
    assert!(refused.contains("only your backend"), "{refused}");

    let record = async |options: Value| {
        let start = json!({ "type": "startRecording", "options": options });
        let (status, r) = api.call("POST", "/v1/rooms/r/actions", Some(start)).await;
        assert_eq!(status, 200, "{r}");
        r["created"].as_str().unwrap().to_owned()
    };
    let with_own = record(json!({ "audioOnly": true, "webhookUrl": own })).await;
    let without = record(json!({ "audioOnly": true })).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (_, state) = api.call("GET", &format!("/v1/recordings/{with_own}"), None).await;
    assert_eq!(api.call("DELETE", "/v1/rooms/r", None).await.0, 204);
    // A room that names no address uses the one in the settings.
    assert_eq!(api.call("POST", "/v1/rooms", Some(json!({ "name": "plain" }))).await.0, 200);

    // Everything one address gets until `last` has come.
    let mut texts = vec![info.to_string(), state.to_string()];
    let mut until = async |hooks: &mut mpsc::UnboundedReceiver<(String, axum::body::Bytes)>, last| {
        let mut got = vec![];
        while !got.iter().any(|(k, _)| *k == last) {
            let next = tokio::time::timeout(Duration::from_secs(10), hooks.recv()).await;
            let (_, body) = next.expect("another webhook").unwrap();
            texts.push(String::from_utf8(body.to_vec()).unwrap());
            let e: WebhookEvent = serde_json::from_slice(&body).unwrap();
            got.push((e.event, e.recording.map(|r| r.id)));
        }
        got
    };
    let id = Some(with_own);
    assert_eq!(
        until(&mut at_own, RecordingEnded).await,
        [(RecordingStarted, id.clone()), (RecordingEnded, id)]
    );
    let got = until(&mut at_rooms, RecordingEnded).await;
    let kinds: Vec<_> = got.iter().map(|(k, _)| *k).collect();
    for k in [RoomStarted, ParticipantJoined, ParticipantLeft, RoomFinished] {
        assert!(kinds.contains(&k), "{k:?} missing from {kinds:?}");
    }
    assert!(got.iter().filter_map(|(_, r)| r.as_ref()).all(|r| *r == without), "{got:?}");
    assert_eq!(until(&mut at_usual, RoomStarted).await, [(RoomStarted, None)]);
    // Whoever hears about a room or recording doesn't learn the addresses.
    assert!(texts.iter().all(|t| !t.contains("/hook") && !t.contains("webhookUrl")), "{texts:?}");
    assert!(ann.state(|s| s.messages.iter().all(|m| !format!("{m:?}").contains("/hook"))));
}

#[tokio::test(flavor = "multi_thread")]
async fn recordings_and_live_streams() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("server-recordings");
    let _ = std::fs::remove_dir_all(&dir);
    let (url, mut hooks) = receiver().await;
    let vars = [("MEETKIT_WEBHOOK_URLS", url.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let base = format!("http://{}", s.address);
    let api = Api { base: base.clone(), token: admin() };
    let small = json!({ "width": 320, "height": 180, "file": false });
    let config = json!({ "name": "show", "config": { "hls": small } });
    assert_eq!(api.call("POST", "/v1/rooms", Some(config)).await.0, 200);
    let clip = Arc::new(Clip::colour(320, 180, Colour::GREEN, false, false));
    let camera = Publish::Video { source: TrackSource::Camera, layers: vec![clip] };
    let ann = join(&s, "show", "ann", vec![camera]).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();

    let options = json!({ "width": 320, "height": 180, "path": "a/{room}.mp4" });
    let action = json!({ "type": "startRecording", "options": options });
    let (status, r) = api.call("POST", "/v1/rooms/show/actions", Some(action)).await;
    assert_eq!(status, 200, "{r}");
    let id = r["created"].as_str().unwrap().to_owned();

    // The stream appears by itself and its address is announced.
    let get = |path: String| reqwest::get(format!("{base}{path}"));
    let mut playlist = String::new();
    let mut stream = String::new();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_, room) = api.call("GET", "/v1/rooms/show", None).await;
        let Some(url) = room["hlsUrl"].as_str() else { continue };
        stream = url.trim_end_matches("live.m3u8").to_owned();
        let r = get(url.into()).await.unwrap();
        if r.status() == 200 {
            assert_eq!(r.headers()["access-control-allow-origin"], "*");
            assert_eq!(r.headers()["cache-control"], "public, max-age=1");
            playlist = r.text().await.unwrap();
            if playlist.contains("1.m4s") {
                break;
            }
        }
    }
    assert!(playlist.contains("#EXT-X-MAP") && playlist.contains("1.m4s"), "{playlist}");
    let mut joined = vec![];
    for file in ["init.mp4", "0.m4s", "1.m4s"] {
        joined.extend(get(format!("{stream}{file}")).await.unwrap().bytes().await.unwrap());
    }
    let early = get(format!("{stream}99.m4s")).await.unwrap();
    assert_eq!(
        (early.status().as_u16(), &early.headers()["cache-control"]),
        (404, &"no-store".parse().unwrap())
    );
    let copy = dir.join("stream.mp4");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&copy, joined).unwrap();
    let args = [
        "-v",
        "warning",
        "-show_entries",
        "stream=codec_name,nb_read_frames",
        "-count_frames",
        "-of",
        "json",
    ];
    let out = std::process::Command::new("ffprobe").args(args).arg(&copy).output().unwrap();
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["streams"][0]["codec_name"], "h264");

    let (_, r) = api.call("GET", &format!("/v1/recordings/{id}"), None).await;
    assert_eq!(r["status"], "active");

    // A raw recording, rendered afterwards.
    let options = json!({ "mode": "raw", "path": "a/raw.mkraw" });
    let action = json!({ "type": "startRecording", "options": options });
    let (_, r) = api.call("POST", "/v1/rooms/show/actions", Some(action)).await;
    let raw = r["created"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(api.call("POST", &format!("/v1/recordings/{raw}/stop"), None).await.0, 204);
    let mut wait = async |id: &str| loop {
        let next = tokio::time::timeout(Duration::from_secs(5), hooks.recv()).await;
        let e: WebhookEvent = serde_json::from_slice(&next.expect("a webhook").unwrap().1).unwrap();
        match e.recording {
            Some(r) if e.event == WebhookKind::RecordingEnded && r.id == id => break r,
            _ => {}
        }
    };
    assert_eq!(wait(&raw).await.files[0].path, "a/raw.mkraw");
    let own = Grants { room: Some("show".into()), room_record: true, ..Default::default() };
    let scoped = Api { base: base.clone(), token: token("x", own) };
    let body = json!({ "source": "a/raw.mkraw", "room": "show", "options": { "width": 320, "height": 180, "path": "a/later.mp4" } });
    assert_eq!(scoped.call("POST", "/v1/render", Some(body.clone())).await.0, 403);
    let (status, r) = api.call("POST", "/v1/render", Some(body)).await;
    assert_eq!(status, 200, "{r}");
    let later = wait(r["id"].as_str().unwrap()).await;
    assert_eq!((later.room.as_str(), later.files[0].path.as_str()), ("show", "a/later.mp4"));
    assert!((1_500..3_000).contains(&later.duration_ms));
    let (_, r) = api.call("GET", &format!("/v1/recordings/{}", later.id), None).await;
    assert_eq!(r["status"], "complete");
    let bad = json!({ "source": "../secret", "options": {} });
    assert_eq!(api.call("POST", "/v1/render", Some(bad)).await.0, 422);

    // Stopping the server finishes the file and still delivers the news.
    s.stop(Duration::from_secs(10)).await;
    let ended = wait(&id).await;
    assert_eq!(ended.status, RecordingStatus::Complete);
    assert_eq!(ended.files[0].path, "a/show.mp4");
    assert_eq!(std::fs::metadata(dir.join("a/show.mp4")).unwrap().len(), ended.files[0].size);
}
