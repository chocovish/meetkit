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
    connect(&s.address.to_string(), identity, token, resume, publish).await
}

async fn connect(
    address: &str,
    identity: &str,
    token: String,
    resume: Option<String>,
    publish: Vec<Publish>,
) -> Bot {
    let signal = Signal::connect(&format!("ws://{address}/rtc")).await.unwrap();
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
        [RecordingStarted, RecordingQueued, RecordingComposing, RecordingEnded].map(|k| (k, id.clone()))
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

    // The stream appears by itself, at once, although a file is being recorded too.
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

// ---------------------------------------------------------------- making videos after the call

fn new_folder(name: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn green() -> Vec<Publish> {
    let clip = Arc::new(Clip::colour(320, 180, Colour::GREEN, false, false));
    vec![Publish::Video { source: TrackSource::Camera, layers: vec![clip] }]
}

type Hooks = mpsc::UnboundedReceiver<(String, axum::body::Bytes)>;

async fn next(hooks: &mut Hooks) -> WebhookEvent {
    let next = tokio::time::timeout(Duration::from_secs(60), hooks.recv()).await;
    serde_json::from_slice(&next.expect("another webhook").unwrap().1).unwrap()
}

/// How the next recording ended.
async fn ended(hooks: &mut Hooks) -> RecordingInfo {
    loop {
        let e = next(hooks).await;
        if e.event == WebhookKind::RecordingEnded {
            break e.recording.unwrap();
        }
    }
}

impl Api {
    fn new(s: &Server) -> Self {
        Self { base: format!("http://{}", s.address), token: admin() }
    }
    async fn record(&self, room: &str, options: Value) -> String {
        let mut all = json!({ "width": 320, "height": 180 });
        all.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        let action = json!({ "type": "startRecording", "options": all });
        let (status, r) = self.call("POST", &format!("/v1/rooms/{room}/actions"), Some(action)).await;
        assert_eq!(status, 200, "{r}");
        r["created"].as_str().unwrap().to_owned()
    }
    async fn recording(&self, id: &str) -> Value {
        self.call("GET", &format!("/v1/recordings/{id}"), None).await.1
    }
    async fn metric(&self, name: &str) -> Option<u64> {
        let r = reqwest::Client::new().get(format!("{}/metrics", self.base)).bearer_auth("m");
        let text = r.send().await.unwrap().text().await.unwrap();
        text.lines().find_map(|l| l.strip_prefix(&format!("meetkit_{name} "))?.parse().ok())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn videos_are_made_one_at_a_time_after_the_call() {
    let dir = new_folder("server-queue");
    let (url, mut hooks) = receiver().await;
    let vars = [
        ("MEETKIT_WEBHOOK_URLS", url.as_str()),
        ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap()),
        ("MEETKIT_METRICS_TOKEN", "m"),
    ];
    let s = start(&vars).await;
    let api = Api::new(&s);
    let ann = join(&s, "r", "ann", green()).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    // The old name of the mode still works.
    let plain =
        api.record("r", json!({ "mode": "live", "rawPath": "raw/plain.mkraw", "path": "plain.mp4" })).await;
    let kept =
        api.record("r", json!({ "keepRaw": true, "rawPath": "raw/kept.mkraw", "path": "kept.mp4" })).await;
    let third = api.record("r", json!({ "rawPath": "raw/third.mkraw", "path": "third.mp4" })).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(api.recording(&plain).await["status"], "active");
    assert!(!dir.join("plain.mp4").exists());
    assert_eq!(api.call("DELETE", "/v1/rooms/r", None).await.0, 204);

    let (mut most, mut waited) = (0, false);
    let mut events = vec![];
    let mut done = vec![];
    while done.len() < 3 {
        tokio::select! {
            e = next(&mut hooks) => if let Some(r) = e.recording {
                events.push((e.event, r.id.clone()));
                if e.event == WebhookKind::RecordingEnded {
                    // The room is described as it was.
                    assert_eq!(e.room.name, "r");
                    assert!(!e.room.sid.is_empty());
                    done.push(r);
                }
            },
            () = tokio::time::sleep(Duration::from_millis(10)) => {
                most = most.max(api.metric("jobs_running").await.unwrap());
                waited |= api.metric("jobs_waiting").await.unwrap() > 0;
                let all = api.call("GET", "/v1/rooms/r/recordings", None).await.1;
                let composing = all.as_array().unwrap().iter().filter(|r| r["status"] == "composing");
                assert!(composing.count() <= 1, "{all}");
            }
        }
    }
    assert_eq!((most, waited), (1, true));
    use WebhookKind::*;
    for id in [&plain, &kept, &third] {
        let of: Vec<_> = events.iter().filter(|(_, r)| r == id).map(|(k, _)| *k).collect();
        assert_eq!(of, [RecordingStarted, RecordingQueued, RecordingComposing, RecordingEnded]);
        assert_eq!(api.recording(id).await["status"], "complete");
    }
    for r in &done {
        assert_eq!((r.status, &r.error), (RecordingStatus::Complete, &None));
        assert!((5_000..8_000).contains(&r.duration_ms), "{}", r.duration_ms);
        assert_eq!(std::fs::metadata(dir.join(&r.files[0].path)).unwrap().len(), r.files[0].size);
        assert_eq!(r.raw_file.as_ref().map(|f| f.path.as_str()), (r.id == kept).then_some("raw/kept.mkraw"));
    }
    let left: Vec<_> = std::fs::read_dir(dir.join("raw")).unwrap().map(|f| f.unwrap().file_name()).collect();
    assert_eq!(left, ["kept.mkraw"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(std::fs::read_dir(dir.join(".meetkit/jobs")).unwrap().count(), 0);
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_can_follow_everything() {
    let dir = new_folder("server-status");
    let (url, mut hooks) = receiver().await;
    let vars = [("MEETKIT_WEBHOOK_URLS", url.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let api = Api::new(&s);
    let status = async || {
        let (code, r) = api.call("GET", "/v1/status", None).await;
        assert_eq!(code, 200, "{r}");
        r
    };
    let own = Grants { room: Some("r".into()), room_list: true, ..Default::default() };
    let scoped = Api { base: api.base.clone(), token: token("x", own) };
    assert_eq!(scoped.call("GET", "/v1/status", None).await.0, 403);
    // A room in which nobody is isn't a call.
    assert_eq!(api.call("POST", "/v1/rooms", Some(json!({ "name": "empty" }))).await.0, 200);
    let now = status().await;
    assert_eq!((now["role"].as_str(), now["composeLimit"].as_u64()), (Some("all"), Some(1)));
    assert_eq!((&now["calls"], &now["recording"], now.get("redisConnected")), (&json!([]), &json!([]), None));

    // Much movement in a large picture takes a while to encode.
    let clip = Arc::new(Clip::colour(1280, 720, Colour::GREEN, false, true));
    let busy = vec![Publish::Video { source: TrackSource::Camera, layers: vec![clip] }];
    let ann = join(&s, "r", "ann", busy).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    let large = |path: &str| json!({ "path": path, "width": 3840, "height": 2160, "fps": 60 });
    let first = api.record("r", large("1.mp4")).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let now = status().await;
    assert_eq!((&now["calls"][0]["name"], &now["calls"][0]["participantCount"]), (&json!("r"), &json!(1)));
    assert_eq!(ids(&now["recording"]), [&first]);
    assert_eq!(api.call("POST", &format!("/v1/recordings/{first}/stop"), None).await.0, 204);
    let second = api.record("r", large("2.mp4")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(api.call("POST", &format!("/v1/recordings/{second}/stop"), None).await.0, 204);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let now = status().await;
    assert_eq!((ids(&now["composing"]), ids(&now["queued"])), (vec![first.as_str()], vec![second.as_str()]));
    assert_eq!((now["recording"].as_array().unwrap().len(), now["calls"].as_array().unwrap().len()), (0, 1));

    let (mut told, mut asked) = (vec![], vec![]);
    loop {
        tokio::select! {
            e = next(&mut hooks) => match (e.event, e.recording) {
                (WebhookKind::RecordingComposing, Some(r)) if r.id == first => {
                    assert_eq!(r.status, RecordingStatus::Composing);
                    told.push(r.progress.unwrap());
                }
                (WebhookKind::RecordingEnded, Some(r)) if r.id == first => {
                    assert_eq!((r.status, r.progress), (RecordingStatus::Complete, None));
                    break;
                }
                _ => {}
            },
            () = tokio::time::sleep(Duration::from_millis(50)) => {
                asked.extend(api.recording(&first).await["progress"].as_u64());
            }
        }
    }
    println!("told {told:?}, asked {asked:?}");
    assert_eq!(told[0], 0);
    assert!(told.len() >= 3 && told.windows(2).all(|p| p[1] >= p[0] + 5) && told.iter().all(|p| *p < 100));
    assert!(asked.is_sorted() && asked.iter().any(|p| (20..80).contains(p)));
    let r = ended(&mut hooks).await;
    assert_eq!((r.id, r.status), (second, RecordingStatus::Complete));
    let now = status().await;
    assert_eq!((&now["composing"], &now["queued"]), (&json!([]), &json!([])));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_video_keeps_the_raw_recording() {
    let dir = new_folder("server-failure");
    let (url, mut hooks) = receiver().await;
    let vars = [("MEETKIT_WEBHOOK_URLS", url.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let api = Api::new(&s);
    let ann = join(&s, "r", "ann", green()).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    // A folder is in the way of the video.
    std::fs::create_dir_all(dir.join("a.mp4/in-the-way")).unwrap();
    let id = api.record("r", json!({ "rawPath": "a.mkraw", "path": "a.mp4" })).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(api.call("POST", &format!("/v1/recordings/{id}/stop"), None).await.0, 204);
    let r = ended(&mut hooks).await;
    assert_eq!((&r.id, r.status), (&id, RecordingStatus::Failed));
    assert!(r.error.is_some());
    assert_eq!(r.raw_file.unwrap().path, "a.mkraw");
    // So it can be tried again.
    let body = json!({ "source": "a.mkraw", "options": { "width": 320, "height": 180, "path": "b.mp4" } });
    let (status, again) = api.call("POST", "/v1/render", Some(body)).await;
    assert_eq!((status, again["status"].as_str()), (200, Some("queued")));
    let r = ended(&mut hooks).await;
    assert_eq!((r.id.as_str(), r.status), (again["id"].as_str().unwrap(), RecordingStatus::Complete));
    assert!(dir.join("a.mkraw").exists() && dir.join("b.mp4").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_room_with_a_stream_can_be_recorded_by_the_same_setting() {
    let dir = new_folder("server-both");
    let (url, mut hooks) = receiver().await;
    let vars = [("MEETKIT_WEBHOOK_URLS", url.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let api = Api::new(&s);
    let hls = json!({ "width": 320, "height": 180, "path": "show.mp4" });
    let config = json!({ "name": "r", "config": { "hls": hls } });
    assert_eq!(api.call("POST", "/v1/rooms", Some(config)).await.0, 200);
    let _ann = join(&s, "r", "ann", green()).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (_, all) = api.call("GET", "/v1/rooms/r/recordings", None).await;
    let streams: Vec<bool> = all.as_array().unwrap().iter().map(|r| r["hlsUrl"].is_string()).collect();
    assert_eq!(streams.iter().filter(|s| **s).count(), 1, "{all}");
    assert_eq!(streams.len(), 2, "{all}");
    assert_eq!(api.call("DELETE", "/v1/rooms/r", None).await.0, 204);
    let both = [ended(&mut hooks).await, ended(&mut hooks).await];
    assert!(both.iter().all(|r| r.status == RecordingStatus::Complete), "{both:?}");
    let files: Vec<_> = both.iter().flat_map(|r| &r.files).map(|f| f.path.as_str()).collect();
    assert_eq!(files, ["show.mp4"]);
    assert!(dir.join("show.mp4").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_videos_survive_a_restart() {
    let dir = new_folder("server-restart");
    let (url, mut hooks) = receiver().await;
    let vars = [("MEETKIT_WEBHOOK_URLS", url.as_str()), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())];
    let s = start(&vars).await;
    let api = Api::new(&s);
    let ann = join(&s, "r", "ann", green()).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    // Too many for the moment that stopping takes.
    let mut ids = vec![];
    for n in 0..12 {
        let options = json!({ "path": format!("{n}.mp4"), "width": 1920, "height": 1080 });
        ids.push(api.record("r", options).await);
    }
    // This one brings its storage along, and that is never written down.
    let own = json!({ "path": "own.mp4", "rawPath": "own.mkraw", "storage": { "type": "local" } });
    let bob = join(&s, "later", "bob", green()).await;
    bob.wait("joined", |s| s.joined.clone()).await.unwrap();
    let own = api.record("later", own).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // So that it is the last in the queue.
    assert_eq!(api.call("DELETE", "/v1/rooms/r", None).await.0, 204);
    tokio::time::sleep(Duration::from_millis(100)).await;
    s.stop(Duration::from_millis(1)).await;
    let jobs = std::fs::read_dir(dir.join(".meetkit/jobs")).unwrap().count();
    assert!(jobs > 0, "nothing was left to do");

    let s = start(&vars).await;
    let api = Api::new(&s);
    let mut done = vec![];
    for n in 0..13 {
        let r = ended(&mut hooks).await;
        if r.id == own {
            assert_eq!(r.status, RecordingStatus::Failed);
            assert!(r.error.unwrap().contains("own.mkraw") && dir.join("own.mkraw").exists());
            continue;
        }
        assert_eq!((r.status, &r.error), (RecordingStatus::Complete, &None));
        assert!(dir.join(&r.files[0].path).exists());
        if n == 12 {
            assert_eq!(api.recording(&r.id).await["status"], "complete");
        }
        done.push(r.id);
    }
    println!("{jobs} were left");
    done.sort();
    ids.sort();
    assert_eq!(done, ids);
}

// ---------------------------------------------------------------- several servers

type Vars = Vec<(String, String)>;

/// Settings for servers that share a queue and a storage, and a way to look into Redis. Every test
/// has a database of its own, which is emptied. `None` unless there is a Redis, such as
/// `redis://127.0.0.1:16379`, and a MinIO as for the tests in `meetkit-recorder`.
async fn cluster(database: u8) -> Option<(Vars, redis::aio::MultiplexedConnection)> {
    let (Ok(url), Ok(s3)) = (std::env::var("MEETKIT_TEST_REDIS"), std::env::var("MEETKIT_TEST_S3")) else {
        println!("skipped: MEETKIT_TEST_REDIS or MEETKIT_TEST_S3 is not set");
        return None;
    };
    let url = format!("{}/{database}", url.trim_end_matches('/'));
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut redis = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("FLUSHDB").exec_async(&mut redis).await.unwrap();
    let vars = [
        ("MEETKIT_REDIS_URL", url.as_str()),
        ("MEETKIT_S3_BUCKET", "meetkit-test"),
        ("MEETKIT_S3_ENDPOINT", &s3),
        ("MEETKIT_S3_REGION", "us-east-1"),
        ("MEETKIT_S3_ACCESS_KEY", "minioadmin"),
        ("MEETKIT_S3_SECRET_KEY", "minioadmin"),
        ("MEETKIT_METRICS_TOKEN", "m"),
    ];
    Some((vars.map(|(k, v)| (k.into(), v.into())).into(), redis))
}

async fn start_as(role: &str, vars: &Vars, more: &[(&str, &str)]) -> Server {
    let mut all: Vec<(&str, &str)> = vec![("MEETKIT_ROLE", role)];
    all.extend(more);
    all.extend(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    start(&all).await
}

/// Everything in Redis but what is known of recordings.
async fn jobs_in(redis: &mut redis::aio::MultiplexedConnection) -> (u64, Vec<String>) {
    let waiting = redis::cmd("XLEN").arg("meetkit:jobs").query_async(redis).await.unwrap();
    let keys = redis::cmd("KEYS").arg("meetkit:job:*").query_async(redis).await.unwrap();
    (waiting, keys)
}

fn unique() -> String {
    format!("t{}", now_ms())
}

#[tokio::test(flavor = "multi_thread")]
async fn recorders_share_the_work() {
    let Some((vars, mut redis)) = cluster(1).await else { return };
    let (url, mut hooks) = receiver().await;
    let rtc = start_as("rtc", &vars, &[("MEETKIT_WEBHOOK_URLS", &url)]).await;
    let api = Api::new(&rtc);
    let room = unique();
    let ann = join(&rtc, &room, "ann", green()).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();

    // Nobody else could read a local file.
    let local = |mode: &str| {
        let options = json!({ "mode": mode, "storage": { "type": "local" }, "path": "x.mkraw" });
        json!({ "type": "startRecording", "options": options })
    };
    let actions = format!("/v1/rooms/{room}/actions");
    let (status, e) = api.call("POST", &actions, Some(local("composed"))).await;
    assert!(status == 422 && e["error"].as_str().unwrap().contains("S3"), "{status} {e}");
    let (status, raw) = api.call("POST", &actions, Some(local("raw"))).await;
    assert_eq!(status, 200, "{raw}");
    let raw = raw["created"].as_str().unwrap().to_owned();

    let mut ids = vec![];
    for n in 0..10 {
        ids.push(
            api.record(
                &room,
                json!({ "path": format!("{room}/{n}.mp4"), "rawPath": format!("{room}/{n}.mkraw") }),
            )
            .await,
        );
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(api.call("DELETE", &format!("/v1/rooms/{room}"), None).await.0, 204);
    assert_eq!(ended(&mut hooks).await.id, raw);

    // They wait until there is a recorder.
    for _ in 0..50 {
        if api.metric("jobs_waiting").await == Some(10) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(api.metric("jobs_waiting").await, Some(10));
    assert_eq!(api.recording(&ids[0]).await["status"], "queued");
    let now = api.call("GET", "/v1/status", None).await.1;
    assert_eq!(
        (&now["role"], &now["composeLimit"], &now["redisConnected"]),
        (&json!("rtc"), &json!(0), &json!(true))
    );
    let mut waiting = self::ids(&now["queued"]);
    waiting.sort();
    let mut all: Vec<_> = ids.iter().map(String::as_str).collect();
    all.sort();
    assert_eq!(waiting, all);
    let recorders = [
        start_as("recorder", &vars, &[]).await,
        start_as("recorder", &vars, &[]).await,
        start_as("recorder", &vars, &[]).await,
    ];
    let here = Api::new(&recorders[0]);
    assert_eq!(reqwest::get(format!("{}/healthz", here.base)).await.unwrap().status(), 200);
    assert_eq!(here.call("GET", "/v1/rooms", None).await.0, 404);
    assert_eq!(here.call("GET", "/v1/status", None).await.1["role"], "recorder");

    let mut done = vec![];
    for _ in 0..10 {
        let r = ended(&mut hooks).await;
        assert_eq!((r.status, &r.error, &r.raw_file), (RecordingStatus::Complete, &None, &None));
        assert!((2_000..5_000).contains(&r.duration_ms), "{}", r.duration_ms);
        assert_eq!(api.recording(&r.id).await["status"], "complete");
        done.push(r.id);
    }
    done.sort();
    ids.sort();
    assert_eq!(done, ids);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(hooks.try_recv().is_err(), "something was done twice");
    // No keys to the storage stay behind.
    assert_eq!(jobs_in(&mut redis).await, (0, vec![]));

    // The raw recording is gone, so nothing can be made from it any more.
    let body =
        json!({ "source": format!("{room}/0.mkraw"), "options": { "path": format!("{room}/again.mp4") } });
    assert_eq!(api.call("POST", "/v1/render", Some(body)).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_recorder_takes_over_from_a_dead_one() {
    let Some((vars, mut redis)) = cluster(2).await else { return };
    let (url, mut hooks) = receiver().await;
    let rtc = start_as("rtc", &vars, &[("MEETKIT_WEBHOOK_URLS", &url)]).await;
    let api = Api::new(&rtc);
    let room = unique();
    // Much movement in a large picture takes a while to encode.
    let clip = Arc::new(Clip::colour(1280, 720, Colour::GREEN, false, true));
    let busy = vec![Publish::Video { source: TrackSource::Camera, layers: vec![clip] }];
    let ann = join(&rtc, &room, "ann", busy).await;
    ann.wait("joined", |s| s.joined.clone()).await.unwrap();
    let options = json!({ "path": format!("{room}.mp4"), "width": 3840, "height": 2160, "fps": 60 });
    let id = api.record(&room, options).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(api.call("DELETE", &format!("/v1/rooms/{room}"), None).await.0, 204);

    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut doomed = std::process::Command::new(env!("CARGO_BIN_EXE_meetkit-server"))
        .envs(vars.iter().cloned())
        .envs([("MEETKIT_KEYS", format!("key:{SECRET}")), ("MEETKIT_ROLE", "recorder".into())])
        .envs([("PORT", port.to_string()), ("MEETKIT_BIND_IP", "127.0.0.1".into())])
        .spawn()
        .unwrap();
    for _ in 0..1_000 {
        if api.recording(&id).await["status"] == "composing" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    doomed.kill().unwrap();
    doomed.wait().unwrap();
    assert_eq!(api.recording(&id).await["status"], "composing", "it was too fast to be killed");

    // The server with the calls sees what recorders do.
    let now = api.call("GET", "/v1/status", None).await.1;
    assert!(ids(&now["composing"]) == [&id] && now["composing"][0]["progress"].is_u64(), "{now}");

    // One that is asked to stop gives its job back at once.
    let polite = start_as("recorder", &vars, &[]).await;
    let attempts = async |redis: &mut redis::aio::MultiplexedConnection| -> u32 {
        redis::cmd("HGET").arg(format!("meetkit:job:{id}")).arg("attempts").query_async(redis).await.unwrap()
    };
    let killed = std::time::Instant::now();
    while attempts(&mut redis).await < 2 {
        assert!(killed.elapsed() < Duration::from_secs(80), "nobody took over");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("taken over after {:?}", killed.elapsed());
    assert!(killed.elapsed() > Duration::from_secs(40), "the job was taken from a living recorder");
    polite.stop(Duration::from_secs(20)).await;
    assert_eq!(attempts(&mut redis).await, 1);
    let now = api.call("GET", "/v1/status", None).await.1;
    assert_eq!((ids(&now["queued"]), &now["composing"]), (vec![id.as_str()], &json!([])));

    let _last = start_as("recorder", &vars, &[]).await;
    let r = ended(&mut hooks).await;
    assert_eq!((&r.id, r.status, &r.error), (&id, RecordingStatus::Complete, &None));
    assert!((8_500..12_000).contains(&r.duration_ms), "{}", r.duration_ms);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(hooks.try_recv().is_err());
    assert_eq!(jobs_in(&mut redis).await, (0, vec![]));
}

/// The backend gives its own storage with each request, so the server can't recover anything alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_backend_saves_what_a_crash_cut_off() {
    use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
    let Ok(s3) = std::env::var("MEETKIT_TEST_S3") else {
        println!("skipped: MEETKIT_TEST_S3 is not set");
        return;
    };
    let port = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let address = format!("127.0.0.1:{}", port());
    let mut doomed = std::process::Command::new(env!("CARGO_BIN_EXE_meetkit-server"))
        .envs([("MEETKIT_KEYS", format!("key:{SECRET}")), ("MEETKIT_BIND_IP", "127.0.0.1".into())])
        .envs([("PORT", address[10..].to_string()), ("MEETKIT_TCP_PORT", port().to_string())])
        .envs([("MEETKIT_UDP_PORT", udp.to_string())])
        .spawn()
        .unwrap();
    while tokio::net::TcpStream::connect(&address).await.is_err() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let storage = json!({
        "type": "s3", "endpoint": s3, "bucket": "meetkit-test", "region": "us-east-1",
        "accessKey": "minioadmin", "secretKey": "minioadmin", "pathStyle": true
    });
    let room = unique();
    // Enough data for a part to be uploaded soon.
    let clip = Arc::new(Clip::colour(1280, 720, Colour::GREEN, false, true));
    let mut people = vec![];
    for n in 0..6 {
        let busy = vec![Publish::Video { source: TrackSource::Camera, layers: vec![clip.clone()] }];
        let g = Grants { room: Some(room.clone()), room_join: true, ..Default::default() };
        let who = format!("p{n}");
        people.push(connect(&address, &who, token(&who, g), None, busy).await);
    }
    people[0].wait("joined", |s| s.joined.clone()).await.unwrap();
    let api = Api { base: format!("http://{address}"), token: admin() };
    let id = api.record(&room, json!({ "storage": storage, "path": format!("{room}/a.mp4") })).await;
    tokio::time::sleep(Duration::from_secs(16)).await;
    doomed.kill().unwrap();
    doomed.wait().unwrap();
    drop(people);

    let dir = new_folder("server-saved");
    let (url, mut hooks) = receiver().await;
    let s = start(&[("MEETKIT_WEBHOOK_URLS", &url), ("MEETKIT_RECORDING_DIR", dir.to_str().unwrap())]).await;
    let api = Api::new(&s);
    let render = async |source: &str, options: Value| {
        let mut body = json!({ "source": source, "options": { "width": 320, "height": 180 } });
        body["options"].as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        api.call("POST", "/v1/render", Some(body)).await
    };
    let to = |name: &str| json!({ "storage": storage, "path": format!("{room}/{name}.mp4") });
    assert_eq!(render(&id, json!({})).await.0, 404, "it isn't in the server's own storage");
    assert_eq!(render("RE_nobody", to("b")).await.0, 404);
    assert_eq!(render(&id, json!({ "storage": storage, "width": 3 })).await.0, 422);
    // For all this server knows, the other one may just be out of its sight.
    let (status, e) = render(&id, to("b")).await;
    assert!(status == 409 && e["error"].as_str().unwrap().contains("seconds"), "{status} {e}");

    // Make it look like some minutes ago.
    let bucket = Bucket::new(s3.parse().unwrap(), UrlStyle::Path, "meetkit-test", "us-east-1").unwrap();
    let keys = Credentials::new("minioadmin", "minioadmin");
    let (http, valid) = (reqwest::Client::new(), Duration::from_secs(60));
    let journal = format!(".meetkit/active/{id}.json");
    let get = bucket.get_object(Some(&keys), &journal).sign(valid);
    let text = http.get(get).send().await.unwrap().text().await.unwrap();
    let mut j: Value = serde_json::from_str(&text).unwrap();
    j["alive_at"] = json!(now_ms() - 181_000);
    let put = bucket.put_object(Some(&keys), &journal).sign(valid);
    assert!(http.put(put).body(j.to_string()).send().await.unwrap().status().is_success());

    // Of two requests at once, only one gets it.
    let short = || json!({ "storage": storage });
    let (one, two) = tokio::join!(render(&id, short()), render(&id, short()));
    let mut codes = [one.0, two.0];
    codes.sort();
    assert!(codes[0] == 200 && codes[1] >= 404, "{one:?} {two:?}");
    let ok = if one.0 == 200 { one.1 } else { two.1 };
    assert_eq!((&ok["id"], &ok["room"], &ok["status"]), (&json!(id), &json!(room), &json!("queued")));
    let r = ended(&mut hooks).await;
    assert_eq!((&r.id, r.status), (&id, RecordingStatus::Complete), "{:?}", r.error);
    assert!(r.error.unwrap().starts_with("interrupted"));
    println!("saved {} ms", r.duration_ms);
    assert!(r.files[0].path.contains(&room) && r.files[0].path.contains(&id), "{:?}", r.files);
    assert!((4_000..17_000).contains(&r.duration_ms), "{}", r.duration_ms);
    let video = bucket.get_object(Some(&keys), &r.files[0].path).sign(valid);
    let video = http.get(video).send().await.unwrap().bytes().await.unwrap();
    assert_eq!((&video[4..8], video.len() as u64), (&b"ftyp"[..], r.files[0].size));
    let gone = bucket.get_object(Some(&keys), &journal).sign(valid);
    assert_eq!(http.get(gone).send().await.unwrap().status(), 404);

    // The raw file is complete now and stays, so there can be more videos of it.
    for source in [&id, &r.raw_file.unwrap().path] {
        let (status, again) = render(source, to("c")).await;
        assert!(status == 200 && again["id"] != json!(id), "{status} {again}");
        assert_eq!(ended(&mut hooks).await.status, RecordingStatus::Complete);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn redis_may_be_away_for_a_while() {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let Some((mut vars, _redis)) = cluster(3).await else { return };
    // Stands between the servers and Redis.
    let real = vars[0].1.trim_start_matches("redis://").to_owned();
    let (address, database) = real.split_once('/').unwrap();
    let address = address.to_owned();
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    vars[0].1 = format!("redis://{}/{database}", proxy.local_addr().unwrap());
    let open = Arc::new(AtomicBool::new(false));
    let is_open = open.clone();
    tokio::spawn(async move {
        loop {
            let (mut a, _) = proxy.accept().await.unwrap();
            let (address, is_open) = (address.clone(), is_open.clone());
            tokio::spawn(async move {
                if !is_open.load(Relaxed) {
                    return;
                }
                let mut b = tokio::net::TcpStream::connect(address).await.unwrap();
                let closed = async {
                    while is_open.load(Relaxed) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                    () = closed => {}
                }
            });
        }
    });

    let (url, mut hooks) = receiver().await;
    // It isn't there when they start.
    let rtc = start_as("rtc", &vars, &[("MEETKIT_WEBHOOK_URLS", &url)]).await;
    let _recorder = start_as("recorder", &vars, &[]).await;
    let api = Api::new(&rtc);
    for round in 0..2 {
        let room = format!("{}-{round}", unique());
        let ann = join(&rtc, &room, "ann", green()).await;
        ann.wait("joined", |s| s.joined.clone()).await.unwrap();
        let id = api.record(&room, json!({ "path": format!("{room}.mp4") })).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(api.call("DELETE", &format!("/v1/rooms/{room}"), None).await.0, 204);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(api.recording(&id).await["status"], "queued");
        let now = api.call("GET", "/v1/status", None).await.1;
        assert!(now["redisConnected"] == false && ids(&now["queued"]) == [&id], "{now}");
        open.store(true, Relaxed);
        let r = ended(&mut hooks).await;
        assert_eq!((&r.id, r.status, &r.error), (&id, RecordingStatus::Complete, &None));
        // And now it goes away while they run.
        open.store(false, Relaxed);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
