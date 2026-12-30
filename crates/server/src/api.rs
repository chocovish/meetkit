//! The HTTP API for your backend.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequestParts, Path, State, WebSocketUpgrade};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use meetkit_core::{NodeError, Recorder};
use meetkit_protocol::*;
use meetkit_recorder::RenderError;
use serde::Deserialize;
use serde_json::json;
use sha2::Digest;

use crate::{App, Role, recordings, signal};

type Shared = State<Arc<App>>;
type Body<T> = Result<Json<T>, JsonRejection>;

const MAX_MESSAGE: usize = 256 * 1024;

pub fn router(app: Arc<App>) -> Router {
    let router = Router::new()
        .route("/healthz", get(health))
        .route("/metrics", get(metrics))
        .route("/v1/status", get(status));
    // A server that only makes videos has nothing else to say.
    let router = if app.config.role == Role::Recorder { router } else { router.merge(calls()) };
    router.layer(map_response(no_store)).with_state(app)
}

fn calls() -> Router<Arc<App>> {
    Router::new()
        .route("/rtc", get(rtc))
        .route("/v1/rooms", post(create_room).get(list_rooms))
        .route("/v1/rooms/{room}", get(get_room).delete(end_room))
        .route("/v1/rooms/{room}/participants", get(list_participants))
        .route("/v1/rooms/{room}/participants/{identity}", get(get_participant))
        .route("/v1/rooms/{room}/actions", post(act))
        .route("/v1/rooms/{room}/data", post(send_data))
        .route("/v1/rooms/{room}/recordings", get(list_recordings))
        .route("/v1/recordings/{id}", get(get_recording))
        .route("/v1/recordings/{id}/stop", post(stop_recording))
        .route("/v1/render", post(render))
        .route("/hls/{id}/{file}", get(hls))
}

/// Answers depend on who asks and when, so a CDN in front of us must not keep them. Only the HLS
/// files say otherwise.
async fn no_store(mut r: Response) -> Response {
    r.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    r
}

pub struct Error(StatusCode, String);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<NodeError> for Error {
    fn from(e: NodeError) -> Self {
        let status = match &e {
            NodeError::RoomNotFound(_) | NodeError::Closed => StatusCode::NOT_FOUND,
            NodeError::RoomExists(_) => StatusCode::CONFLICT,
            NodeError::InvalidName => StatusCode::BAD_REQUEST,
            NodeError::Rejected(_) => StatusCode::UNPROCESSABLE_ENTITY,
            NodeError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, e.to_string())
    }
}

impl From<JsonRejection> for Error {
    fn from(e: JsonRejection) -> Self {
        Self(StatusCode::BAD_REQUEST, e.body_text())
    }
}

/// The verified token of a request.
pub struct Auth(Grants);

impl FromRequestParts<Arc<App>> for Auth {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Error> {
        let denied = |m: String| Error(StatusCode::UNAUTHORIZED, m);
        let value = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        let token = value
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| denied("send a token in the Authorization header".into()))?;
        let claims = verify_token(token, signal::now_secs(), |k| app.config.keys.secret(k))
            .map_err(|e| denied(e.to_string()))?;
        // Webhook signatures are not credentials.
        if claims.sha256.is_some() {
            return Err(denied("this is a webhook signature, not a token".into()));
        }
        Ok(Self(claims.grants))
    }
}

impl Auth {
    /// `granted` says whether the token has the needed right. Tokens for one room only work there.
    fn check(&self, granted: bool, room: Option<&str>) -> Result<(), Error> {
        let in_scope = match (&self.0.room, room) {
            (None, _) => true,
            (Some(own), Some(room)) => own == room,
            (Some(_), None) => false,
        };
        if granted && in_scope {
            return Ok(());
        }
        Err(Error(StatusCode::FORBIDDEN, "the token does not allow this".into()))
    }
}

async fn health(State(app): Shared) -> Response {
    if app.stopping.load(Relaxed) {
        return (StatusCode::SERVICE_UNAVAILABLE, "stopping").into_response();
    }
    "ok".into_response()
}

async fn metrics(State(app): Shared, parts: Parts) -> Response {
    let Some(token) = &app.config.metrics_token else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let sent = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    let hash = |t: &str| sha2::Sha256::digest(t.as_bytes());
    // Comparing hashes takes the same time however much of the token is right.
    if sent.and_then(|v| v.strip_prefix("Bearer ")).map(hash) != Some(hash(token)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let s = app.node.stats();
    let mut rows = vec![
        ("rooms", "gauge", s.rooms as u64),
        ("participants", "gauge", s.participants as u64),
        ("published_tracks", "gauge", s.published_tracks as u64),
        ("received_bytes_total", "counter", s.bytes_in),
        ("sent_bytes_total", "counter", s.bytes_out),
        ("dropped_packets_total", "counter", s.dropped_packets),
    ];
    if let Some(c) = &app.composer {
        rows.push(("jobs_running", "gauge", c.running() as u64));
        rows.extend(c.waiting().await.map(|n| ("jobs_waiting", "gauge", n)));
    }
    let mut out = String::new();
    for (name, kind, value) in rows {
        out += &format!("# TYPE meetkit_{name} {kind}\nmeetkit_{name} {value}\n");
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out).into_response()
}

async fn status(State(app): Shared, auth: Auth) -> Result<Json<ServerStatus>, Error> {
    auth.check(auth.0.room_list, None)?;
    Ok(Json(recordings::status(&app).await))
}

async fn rtc(State(app): Shared, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| signal::serve(app, socket))
}

#[derive(Deserialize)]
struct CreateRoom {
    name: String,
    #[serde(default)]
    config: RoomConfig,
}

async fn create_room(
    State(app): Shared,
    auth: Auth,
    body: Body<CreateRoom>,
) -> Result<Json<RoomInfo>, Error> {
    let Json(b) = body?;
    auth.check(auth.0.room_create, Some(&b.name))?;
    Ok(Json(app.node.create_room(&b.name, b.config).await?))
}

async fn list_rooms(State(app): Shared, auth: Auth) -> Result<Json<Vec<RoomInfo>>, Error> {
    auth.check(auth.0.room_list, None)?;
    Ok(Json(app.node.rooms().await))
}

async fn get_room(State(app): Shared, auth: Auth, Path(room): Path<String>) -> Result<Json<RoomInfo>, Error> {
    auth.check(auth.0.room_list || auth.0.room_admin, Some(&room))?;
    Ok(Json(app.node.room(&room)?.info().await?))
}

async fn end_room(State(app): Shared, auth: Auth, Path(room): Path<String>) -> Result<StatusCode, Error> {
    auth.check(auth.0.room_create || auth.0.room_admin, Some(&room))?;
    app.node.room(&room)?.moderate(ModerationAction::End).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_participants(
    State(app): Shared,
    auth: Auth,
    Path(room): Path<String>,
) -> Result<Json<Vec<ParticipantInfo>>, Error> {
    auth.check(auth.0.room_admin || auth.0.room_list, Some(&room))?;
    Ok(Json(app.node.room(&room)?.participants().await?))
}

async fn get_participant(
    State(app): Shared,
    auth: Auth,
    Path((room, identity)): Path<(String, String)>,
) -> Result<Json<ParticipantInfo>, Error> {
    auth.check(auth.0.room_admin || auth.0.room_list, Some(&room))?;
    let all = app.node.room(&room)?.participants().await?;
    let found = all.into_iter().find(|p| p.identity == identity);
    found.map(Json).ok_or(Error(StatusCode::NOT_FOUND, "no such participant".into()))
}

async fn act(
    State(app): Shared,
    auth: Auth,
    Path(room): Path<String>,
    body: Body<ModerationAction>,
) -> Result<Json<serde_json::Value>, Error> {
    let Json(action) = body?;
    let granted = if action.needs_record_grant() { auth.0.room_record } else { auth.0.room_admin };
    auth.check(granted, Some(&room))?;
    let created = app.node.room(&room)?.moderate(action).await?;
    Ok(Json(json!({ "created": created })))
}

#[derive(Deserialize)]
struct SendData {
    #[serde(default)]
    topic: Option<String>,
    /// Base64.
    payload: String,
    #[serde(default)]
    to: Vec<String>,
}

async fn send_data(
    State(app): Shared,
    auth: Auth,
    Path(room): Path<String>,
    body: Body<SendData>,
) -> Result<StatusCode, Error> {
    let Json(b) = body?;
    auth.check(auth.0.room_admin, Some(&room))?;
    app.node.room(&room)?.send_data(b.topic, b.payload, b.to);
    Ok(StatusCode::NO_CONTENT)
}

async fn list_recordings(
    State(app): Shared,
    auth: Auth,
    Path(room): Path<String>,
) -> Result<Json<Vec<RecordingInfo>>, Error> {
    auth.check(auth.0.room_record || auth.0.room_list, Some(&room))?;
    Ok(Json(recordings::of_room(&app, &room).await))
}

async fn get_recording(
    State(app): Shared,
    auth: Auth,
    Path(id): Path<String>,
) -> Result<Json<RecordingInfo>, Error> {
    // Which room it belongs to is only known afterwards, so don't reveal whether it exists.
    let found = recordings::find(&app, &id).await;
    let room = found.as_ref().map_or("", |r| &r.room);
    auth.check(auth.0.room_record || auth.0.room_list, Some(room))?;
    found.map(Json).ok_or(Error(StatusCode::NOT_FOUND, "no such recording".into()))
}

async fn stop_recording(State(app): Shared, auth: Auth, Path(id): Path<String>) -> Result<StatusCode, Error> {
    let found = recordings::find(&app, &id).await;
    auth.check(auth.0.room_record, Some(found.as_ref().map_or("", |r| &r.room)))?;
    let recorder = app.recorder.as_ref().ok_or_else(no_recorder)?;
    recorder.stop(&id).map_err(|e| Error(StatusCode::NOT_FOUND, e))?;
    Ok(StatusCode::NO_CONTENT)
}

fn no_recorder() -> Error {
    Error(StatusCode::UNPROCESSABLE_ENTITY, "recording is not enabled on this server".into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Render {
    /// Path of a raw recording in the storage named by the options or the server's own, or the id
    /// of a recording. It may have been cut off by a crash.
    source: String,
    /// Reported with the result.
    #[serde(default)]
    room: String,
    #[serde(default)]
    options: RecordingOptions,
}

async fn render(State(app): Shared, auth: Auth, body: Body<Render>) -> Result<Json<RecordingInfo>, Error> {
    let Json(r) = body?;
    // It can read and write anywhere in the storage, so a token for one room isn't enough.
    auth.check(auth.0.room_record, None)?;
    let recorder = app.recorder.as_ref().ok_or_else(no_recorder)?;
    let composer = app.composer.as_ref().ok_or_else(no_recorder)?;
    let source = recordings::source(&app, &r.source).await.map_err(|e| Error(StatusCode::CONFLICT, e))?;
    let made = recorder.render(meetkit_core::new_id("RE"), r.room, &source, r.options).await;
    let job = made.map_err(|e| match e {
        RenderError::Invalid(e) => Error(StatusCode::UNPROCESSABLE_ENTITY, e),
        RenderError::Missing(e) => Error(StatusCode::NOT_FOUND, e),
        RenderError::Busy(e) => Error(StatusCode::CONFLICT, e),
        RenderError::Storage(e) => Error(StatusCode::BAD_GATEWAY, e),
    })?;
    let info = job.info.clone();
    composer.add(job);
    Ok(Json(info))
}

/// Whoever knows the address may watch: its random id works like a password.
async fn hls(State(app): Shared, Path((id, file)): Path<(String, String)>) -> Response {
    let found = app.recorder.as_ref().and_then(|r| r.hls(&id)?.file(&file));
    let open = (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    let Some((data, kind)) = found else { return (StatusCode::NOT_FOUND, [open]).into_response() };
    // The playlist changes with every segment, everything else never.
    let cache = if file.ends_with(".m3u8") { "public, max-age=1" } else { "public, max-age=3600" };
    let headers = [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache), open];
    (headers, data).into_response()
}
