//! Joining, moderation, webinars and everything else that isn't media.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use common::*;
use meetkit_bot::media::Colour;
use meetkit_bot::{Bot, State};
use meetkit_core::Recorder;
use meetkit_core::tap::{Tap, TapEvent};
use meetkit_protocol::ModerationAction as A;
use meetkit_protocol::*;

fn names(b: &Bot) -> Vec<String> {
    let mut n: Vec<String> = b.state(|s| s.participants.keys().cloned().collect());
    n.sort();
    n
}

async fn joined(b: &Bot) -> JoinedState {
    b.wait("joined", |s| s.joined.clone()).await.unwrap()
}

async fn knows(b: &Bot, who: &[&str]) {
    let want: Vec<String> = who.iter().map(|s| s.to_string()).collect();
    b.wait(&format!("{want:?}"), |s: &State| {
        let mut n: Vec<_> = s.participants.keys().cloned().collect();
        n.sort();
        (n == want).then_some(())
    })
    .await
    .unwrap()
}

async fn gone(b: &Bot, why: DisconnectReason) {
    let got = b.wait("a disconnect", |s| s.disconnected).await.unwrap();
    assert_eq!(got, why);
}

fn webinar() -> RoomConfig {
    RoomConfig { kind: RoomKind::Webinar, ..Default::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn webinar_from_backstage_to_the_end() {
    let mut s = server().await;
    s.node.create_room("w", webinar()).await.unwrap();
    let host = s.join_role("w", "host", Role::Host, vec![camera(Colour::RED)]).await;
    let speaker = s.join_role("w", "speaker", Role::Speaker, vec![camera(Colour::BLUE)]).await;
    let ann = s.join("w", "ann", vec![]).await;
    let bob = s.join("w", "bob", vec![]).await;

    // Backstage: the stage sees itself, the audience sees nobody, moderators see all.
    assert_eq!(joined(&ann).await.me.role, Role::Attendee);
    assert_eq!(joined(&ann).await.room.stage, Stage::Backstage);
    knows(&host, &["ann", "bob", "speaker"]).await;
    knows(&speaker, &["host"]).await;
    sees(&speaker, "host", Colour::RED).await;
    assert!(names(&ann).is_empty());
    assert!(speaker.moderate(A::GoLive).await.is_err());

    host.moderate(A::GoLive).await.unwrap();
    knows(&ann, &["host", "speaker"]).await;
    sees(&ann, "host", Colour::RED).await;
    sees(&bob, "speaker", Colour::BLUE).await;
    let count = |s: &State| {
        s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::ParticipantCount { participants, attendees } => Some((*participants, *attendees)),
            _ => None,
        })
    };
    ann.wait("the audience size", |s| (count(s)? == (4, 2)).then_some(())).await.unwrap();

    // The audience can't publish until promoted.
    ann.send(ClientMessage::RaiseHand { raised: true });
    host.wait("a raised hand", |s| s.participants["ann"].hand_raised_at).await.unwrap();
    knows(&bob, &["host", "speaker"]).await;
    host.moderate(A::SetRole { identity: "ann".into(), role: Role::Speaker }).await.unwrap();
    knows(&bob, &["ann", "host", "speaker"]).await;
    ann.wait("publish rights", |s| {
        let me = s.participants.get("ann")?;
        (me.permissions.can_publish && me.hand_raised_at.is_none()).then_some(())
    })
    .await
    .unwrap();
    host.moderate(A::SetRole { identity: "ann".into(), role: Role::Attendee }).await.unwrap();
    knows(&bob, &["host", "speaker"]).await;

    host.moderate(A::End).await.unwrap();
    gone(&bob, DisconnectReason::RoomEnded).await;
    pause(200).await;
    assert!(s.node.room("w").is_err());

    let mut kinds = vec![];
    while let Ok(e) = s.webhooks.try_recv() {
        kinds.push(e.event);
    }
    assert_eq!(kinds.first(), Some(&WebhookKind::RoomStarted));
    assert_eq!(kinds.last(), Some(&WebhookKind::RoomFinished));
    for k in [WebhookKind::WebinarLive, WebhookKind::WebinarEnded, WebhookKind::ParticipantLeft] {
        assert!(kinds.contains(&k), "{k:?} missing from {kinds:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_room_lock_and_bans() {
    let s = server().await;
    let config = RoomConfig { waiting_room: true, ..Default::default() };
    s.node.create_room("m", config).await.unwrap();
    let host = s.join_role("m", "host", Role::Host, vec![]).await;
    joined(&host).await;
    let ann = s.join("m", "ann", vec![]).await;
    let bob = s.join("m", "bob", vec![]).await;
    let in_line = |s: &State| {
        s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::WaitingRoom { waiting } => {
                Some(waiting.iter().map(|w| w.identity.clone()).collect::<Vec<_>>())
            }
            _ => None,
        })
    };
    host.wait("two in line", |s| (in_line(s)? == ["ann", "bob"]).then_some(())).await.unwrap();
    assert!(ann.state(|s| s.joined.is_none()));
    host.moderate(A::Admit { identity: "ann".into() }).await.unwrap();
    joined(&ann).await;
    host.moderate(A::Deny { identity: "bob".into() }).await.unwrap();
    gone(&bob, DisconnectReason::Denied).await;

    host.moderate(A::SetLocked { locked: true }).await.unwrap();
    let late = s.join_as("m", "late", Join::default()).await;
    assert!(matches!(late, Err(DisconnectReason::RoomLocked)));
    host.moderate(A::SetLocked { locked: false }).await.unwrap();

    let ban = A::Remove { identity: "ann".into(), reason: Some("spam".into()), ban: true };
    host.moderate(ban).await.unwrap();
    gone(&ann, DisconnectReason::Banned).await;
    let again = s.join_as("m", "ann", Join::default()).await;
    assert!(matches!(again, Err(DisconnectReason::Banned)));
}

#[tokio::test(flavor = "multi_thread")]
async fn roles_are_enforced() {
    let s = server().await;
    let host = s.join_role("m", "host", Role::Host, vec![]).await;
    let co = s.join_role("m", "co", Role::CoHost, vec![]).await;
    let ann = s.join("m", "ann", vec![]).await;
    joined(&ann).await;
    let kick = |who: &str| A::Remove { identity: who.into(), reason: None, ban: false };
    assert!(ann.moderate(kick("co")).await.is_err());
    assert!(co.moderate(kick("host")).await.is_err());
    assert!(co.moderate(A::SetRole { identity: "ann".into(), role: Role::Host }).await.is_err());
    assert!(co.moderate(A::End).await.is_err());
    co.moderate(kick("ann")).await.unwrap();
    gone(&ann, DisconnectReason::Removed).await;
    host.moderate(A::SetRole { identity: "co".into(), role: Role::Speaker }).await.unwrap();
    assert!(co.moderate(kick("host")).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_permission_stops_the_track() {
    let s = server().await;
    let host = s.join_role("m", "host", Role::Host, vec![]).await;
    let _ann = s.join("m", "ann", vec![camera(Colour::GREEN), mic()]).await;
    sees(&host, "ann", Colour::GREEN).await;
    let only_mic = vec![TrackSource::Microphone];
    host.moderate(A::SetPermissions { identity: "ann".into(), can_publish_sources: only_mic }).await.unwrap();
    host.wait("the camera to go", |s| {
        let t = &s.participants["ann"].tracks;
        (t.len() == 1 && t[0].source == TrackSource::Microphone).then_some(())
    })
    .await
    .unwrap();
    host.reset_received();
    hears(&host, "ann").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_questions_and_polls() {
    let s = server().await;
    let host = s.join_role("m", "host", Role::Host, vec![]).await;
    let ann = s.join("m", "ann", vec![]).await;
    let bob = s.join("m", "bob", vec![]).await;
    joined(&bob).await;
    let say =
        |text: &str, to: Option<&str>| ClientMessage::Chat { text: text.into(), to: to.map(Into::into) };
    let id = ann.request(say("hello", None)).await.unwrap().unwrap();
    ann.request(say("secret", Some("host"))).await.unwrap();
    let texts = |s: &State| -> Vec<String> {
        let chat = s.messages.iter().filter_map(|m| match m {
            ServerMessage::Chat { message } => Some(message.text.clone()),
            _ => None,
        });
        chat.collect()
    };
    host.wait("both messages", |s| (texts(s) == ["hello", "secret"]).then_some(())).await.unwrap();
    pause(100).await;
    assert_eq!(bob.state(texts), ["hello"]);
    host.moderate(A::DeleteChat { message_id: id }).await.unwrap();
    let late = s.join("m", "late", vec![]).await;
    assert!(joined(&late).await.chat.is_empty());
    host.moderate(A::SetChat { enabled: Some(false), slow_mode: None }).await.unwrap();
    assert!(ann.request(say("more", None)).await.is_err());

    let q = ClientMessage::AskQuestion { text: "why?".into(), anonymous: true };
    let q = ann.request(q).await.unwrap().unwrap();
    bob.request(ClientMessage::UpvoteQuestion { question_id: q.clone(), upvoted: true }).await.unwrap();
    let asked = |s: &State| {
        s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::Question { question } if question.upvotes == 1 => Some(question.from.clone()),
            _ => None,
        })
    };
    assert_eq!(host.wait("the question", asked).await.unwrap().as_deref(), Some("ann"));
    assert_eq!(bob.wait("the question", asked).await.unwrap(), None);

    let poll = host
        .moderate(A::CreatePoll {
            question: "tea?".into(),
            options: vec!["yes".into(), "no".into()],
            multiple: false,
            live_results: false,
        })
        .await
        .unwrap()
        .unwrap();
    ann.request(ClientMessage::VotePoll { poll_id: poll.clone(), choices: vec![0] }).await.unwrap();
    host.moderate(A::ClosePoll { poll_id: poll.clone() }).await.unwrap();
    bob.wait("the result", |s| {
        s.messages.iter().find_map(|m| match m {
            ServerMessage::Poll { poll } if !poll.open => (poll.results == Some(vec![1, 0])).then_some(()),
            _ => None,
        })
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_resume_and_duplicates_replace() {
    let s = server().await;
    let host = s.join_role("m", "host", Role::Host, vec![]).await;
    let ann = s.join("m", "ann", vec![]).await;
    let token = joined(&ann).await.resume_token;
    knows(&host, &["ann"]).await;
    ann.stop();
    drop(ann);
    pause(300).await;
    let resume = Join { resume: Some(token), ..Default::default() };
    let ann = s.join_as("m", "ann", resume).await.unwrap();
    assert!(joined(&ann).await.resumed);
    assert_eq!(host.state(|s| s.count(|m| matches!(m, ServerMessage::ParticipantLeft { .. }))), 0);

    let other = s.join("m", "ann", vec![]).await;
    assert!(!joined(&other).await.resumed);
    gone(&ann, DisconnectReason::DuplicateIdentity).await;
    knows(&host, &["ann"]).await;

    // Gone for longer than the grace period.
    other.stop();
    host.wait("ann to time out", |s| (!s.participants.contains_key("ann")).then_some(())).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn data_and_hidden_participants() {
    let s = server().await;
    let ann = s.join("m", "ann", vec![]).await;
    let hidden = Grants { hidden: true, ..Default::default() };
    let ghost = s.join_as("m", "ghost", Join { grants: hidden, ..Default::default() }).await.unwrap();
    let bob = s.join("m", "bob", vec![]).await;
    knows(&ghost, &["ann", "bob"]).await;
    knows(&ann, &["bob"]).await;
    let data = |to: &[&str]| ClientMessage::SendData {
        topic: Some("t".into()),
        payload: "aGk=".into(),
        to: to.iter().map(|s| s.to_string()).collect(),
    };
    ann.request(data(&["bob"])).await.unwrap();
    ann.request(data(&[])).await.unwrap();
    let got = |s: &State| s.count(|m| matches!(m, ServerMessage::Data { .. }));
    bob.wait("two messages", |s| (got(s) == 2).then_some(())).await.unwrap();
    ghost.wait("one message", |s| (got(s) == 1).then_some(())).await.unwrap();
    assert_eq!(ann.state(got), 0);
}

/// Notes whom a recording is told about, and makes none.
#[derive(Default)]
struct Listener(Mutex<Vec<String>>);

impl Recorder for Listener {
    fn start(&self, tap: Tap, _: RecordingOptions) -> Result<RecordingInfo, String> {
        while let Ok(e) = tap.events.recv_deadline(Instant::now()) {
            if let TapEvent::ParticipantJoined(p) = e {
                self.0.lock().unwrap().push(p.identity);
            }
        }
        Err("only listening".into())
    }
    fn stop(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn pause(&self, _: &str, _: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_layout(&self, _: &str, _: Layout) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn people_keep_the_order_they_came_in() {
    let listener = Arc::new(Listener::default());
    let recorder = listener.clone();
    let s = server_with(|c| c.recorder = Some(recorder)).await;
    s.node.create_room("w", webinar()).await.unwrap();
    // An audience without connections joins so quickly that many share a millisecond.
    let mut came: Vec<String> = (0..50).map(|i| format!("fan{i}")).collect();
    let mut audience = vec![];
    for who in &came {
        let join = Join { delivery: Delivery::Hls, ..Default::default() };
        audience.push(s.join_as("w", who, join).await.unwrap());
    }
    let host = s.join_role("w", "host", Role::Host, vec![]).await;
    let who = |all: Vec<ParticipantInfo>| all.into_iter().map(|p| p.identity).collect::<Vec<_>>();
    assert_eq!(who(joined(&host).await.participants), came);
    came.push("host".into());
    let room = s.node.room("w").unwrap();
    assert_eq!(who(room.participants().await.unwrap()), came);
    assert!(room.moderate(A::StartRecording { options: Default::default() }).await.is_err());
    assert_eq!(*listener.0.lock().unwrap(), came);
}
