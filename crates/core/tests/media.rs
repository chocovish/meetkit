//! Media between real WebRTC clients over real sockets.

mod common;

use common::*;
use meetkit_bot::media::Colour;
use meetkit_bot::{Bot, Options};
use meetkit_protocol::*;

fn demand(bot: &Bot, identity: &str, source: TrackSource, size: (u32, u32)) {
    let sid = bot.state(|s| s.sid(identity, source)).unwrap();
    let d = TrackDemand { sid, subscribed: true, width: size.0, height: size.1 };
    bot.send(ClientMessage::Subscriptions { tracks: vec![d] });
}

async fn waits_for_size(bot: &Bot, identity: &str, size: (usize, usize)) {
    bot.wait(&format!("{identity} at {size:?}"), |s| {
        let (w, h, _) = s.from(identity, TrackSource::Camera)?.picture?;
        ((w, h) == size).then_some(())
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_people_see_and_hear_each_other_over_udp() {
    let s = server().await;
    let a = s.join("r", "ann", vec![camera(Colour::RED), mic()]).await;
    let b = s.join("r", "bob", vec![camera(Colour::BLUE), mic()]).await;
    // It may start with the smallest size.
    sees(&a, "bob", Colour::BLUE).await;
    sees(&b, "ann", Colour::RED).await;
    waits_for_size(&a, "bob", (640, 360)).await;
    waits_for_size(&b, "ann", (640, 360)).await;
    hears(&a, "bob").await;
    hears(&b, "ann").await;
    pause(1_000).await;
    b.state(|s| {
        let r = s.from("ann", TrackSource::Camera).unwrap();
        assert_eq!((r.gaps, r.decode_errors), (0, 0), "{r:?}");
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_works_when_udp_does_not() {
    let s = server().await;
    let options = |publish| Options { publish, decode: true, tcp: Some(s.tcp), ..Default::default() };
    let join = |publish| Join { options: options(publish), ..Default::default() };
    let a = s.join_as("r", "ann", join(vec![camera(Colour::GREEN), mic()])).await.unwrap();
    let b = s.join("r", "bob", vec![camera(Colour::YELLOW), mic()]).await;
    sees(&a, "bob", Colour::YELLOW).await;
    sees(&b, "ann", Colour::GREEN).await;
    hears(&a, "bob").await;
    hears(&b, "ann").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn video_size_follows_the_viewer_and_unused_layers_stop() {
    let s = server().await;
    let a = s.join("r", "ann", vec![camera(Colour::RED)]).await;
    let b = s.join("r", "bob", vec![]).await;
    waits_for_size(&b, "ann", (640, 360)).await;
    demand(&b, "ann", TrackSource::Camera, (1920, 1080));
    waits_for_size(&b, "ann", (1280, 720)).await;
    demand(&b, "ann", TrackSource::Camera, (160, 90));
    waits_for_size(&b, "ann", (320, 180)).await;
    b.state(|s| assert_eq!(s.from("ann", TrackSource::Camera).unwrap().decode_errors, 0));

    let only_small = |s: &meetkit_bot::State| {
        let last = s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::WantedLayers { rids, .. } => Some(rids.clone()),
            _ => None,
        });
        (last == Some(vec!["q".into()])).then_some(())
    };
    a.wait("larger layers to be paused", only_small).await.unwrap();

    // Asking for a paused layer brings it back.
    demand(&b, "ann", TrackSource::Camera, (1280, 720));
    waits_for_size(&b, "ann", (1280, 720)).await;

    // Off screen: nothing is sent, and the sender may stop altogether.
    demand(&b, "ann", TrackSource::Camera, (0, 0));
    pause(500).await;
    b.reset_received();
    pause(500).await;
    b.state(|s| assert!(s.from("ann", TrackSource::Camera).is_none()));
    let nothing = |s: &meetkit_bot::State| {
        let last = s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::WantedLayers { rids, .. } => Some(rids.len()),
            _ => None,
        });
        (last == Some(0)).then_some(())
    };
    a.wait("all layers to be paused", nothing).await.unwrap();
    demand(&b, "ann", TrackSource::Camera, (320, 180));
    sees(&b, "ann", Colour::RED).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_size_that_the_sender_drops_is_replaced_quickly() {
    let s = server().await;
    let a = s.join("r", "ann", vec![camera(Colour::RED)]).await;
    let b = s.join("r", "bob", vec![]).await;
    waits_for_size(&b, "ann", (640, 360)).await;
    a.keep_layers(1);
    let stopped = std::time::Instant::now();
    waits_for_size(&b, "ann", (320, 180)).await;
    let gap = stopped.elapsed().as_millis();
    assert!(gap < 800, "the picture stood still for {gap} ms");
    a.keep_layers(3);
    waits_for_size(&b, "ann", (640, 360)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_loudest_are_forwarded_and_slots_move() {
    let s = server().await;
    let mut talkers = vec![];
    for name in ["t1", "t2", "t3", "t4", "t5"] {
        talkers.push(s.join("r", name, vec![mic()]).await);
    }
    let l = s.join("r", "listener", vec![]).await;
    let heard = |l: &Bot| -> Vec<String> {
        l.state(|s| {
            let names = ["t1", "t2", "t3", "t4", "t5"].iter();
            let on = |n: &&&str| s.from(n, TrackSource::Microphone).is_some_and(|r| r.frames > 10);
            names.filter(on).map(|n| n.to_string()).collect()
        })
    };
    l.wait("three voices", |s| (s.received.values().filter(|r| r.frames > 20).count() >= 3).then_some(()))
        .await
        .unwrap();
    pause(1_000).await;
    let first = heard(&l);
    assert_eq!(first.len(), 3, "{first:?}");

    // When one of them mutes, someone else takes the place.
    let quiet = talkers.iter().find(|t| t.identity == first[0]).unwrap();
    let sid = l.state(|s| s.sid(&first[0], TrackSource::Microphone)).unwrap();
    quiet.send(ClientMessage::SetMuted { sid, muted: true });
    pause(1_000).await;
    l.reset_received();
    pause(1_000).await;
    let second = heard(&l);
    assert_eq!(second.len(), 3, "{second:?}");
    assert!(!second.contains(&first[0]), "{first:?} then {second:?}");
    // All of that without a single renegotiation.
    assert_eq!(l.state(|s| s.offers), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn speakers_are_reported_and_muting_is_enforced() {
    let s = server().await;
    let host = s.join_role("r", "host", Role::Host, vec![]).await;
    let a = s.join("r", "ann", vec![mic()]).await;
    let speaking = |s: &meetkit_bot::State| {
        s.messages.iter().rev().find_map(|m| match m {
            ServerMessage::ActiveSpeakers { speakers } => Some(speakers.clone()),
            _ => None,
        })
    };
    host.wait("ann to be speaking", |s| {
        speaking(s)?.iter().any(|x| x.identity == "ann" && x.level > 0.2).then_some(())
    })
    .await
    .unwrap();
    hears(&host, "ann").await;

    host.moderate(ModerationAction::Mute {
        identity: "ann".into(),
        sid: None,
        source: Some(TrackSource::Microphone),
    })
    .await
    .unwrap();
    a.wait("the mute notice", |s| {
        (s.count(|m| matches!(m, ServerMessage::ForceMuted { .. })) > 0).then_some(())
    })
    .await
    .unwrap();
    host.wait("silence", |s| speaking(s)?.is_empty().then_some(())).await.unwrap();
    assert!(a.moderate(ModerationAction::MuteAll).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn many_cameras_need_few_offers() {
    let s = server().await;
    let watcher = s.join("r", "watcher", vec![]).await;
    let mut people = vec![];
    for (i, c) in Colour::ALL.iter().enumerate() {
        people.push(s.join("r", &format!("p{i}"), vec![camera(*c), mic()]).await);
    }
    for (i, c) in Colour::ALL.iter().enumerate() {
        sees(&watcher, &format!("p{i}"), *c).await;
        let next = (i + 1) % 6;
        sees(&people[i], &format!("p{next}"), Colour::ALL[next]).await;
    }
    watcher.state(|s| {
        assert!(s.offers <= 3, "{} offers", s.offers);
        assert!(s.received.values().all(|r| r.decode_errors == 0), "{:?}", s.received);
    });
    // Leaving frees the slot for the next person.
    drop(people.pop());
    people.push(s.join("r", "late", vec![camera(Colour::CYAN)]).await);
    sees(&watcher, "late", Colour::CYAN).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_recover() {
    let s = server().await;
    let a = s.join("r", "ann", vec![camera(Colour::RED), mic()]).await;
    let b = s.join("r", "bob", vec![camera(Colour::BLUE), mic()]).await;
    sees(&a, "bob", Colour::BLUE).await;
    sees(&b, "ann", Colour::RED).await;
    for fresh in [false, true] {
        a.restart(fresh);
        pause(1_000).await;
        a.reset_received();
        b.reset_received();
        sees(&a, "bob", Colour::BLUE).await;
        sees(&b, "ann", Colour::RED).await;
        hears(&a, "bob").await;
        hears(&b, "ann").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn screen_shares_arrive_in_full_size() {
    let s = server().await;
    let _a = s.join("r", "ann", vec![camera(Colour::RED), screen(Colour::GREEN)]).await;
    let b = s.join("r", "bob", vec![]).await;
    b.wait("the screen", |s| {
        let (w, h, c) = s.from("ann", TrackSource::ScreenShare)?.picture?;
        (is_colour(c, Colour::GREEN) && (w, h) == (1280, 720)).then_some(())
    })
    .await
    .unwrap();
    sees(&b, "ann", Colour::RED).await;
}
