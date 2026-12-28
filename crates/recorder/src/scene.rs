//! Who is in the room and who should be seen.

use std::time::{Duration, Instant};

use meetkit_protocol::{
    Layout, ParticipantInfo, RecordingOptions, Role, TrackInfo, TrackKind, TrackSource,
};

use crate::layout::{Frame, Person, Tile, What, arrange};

/// Talking this long makes someone the speaker, so a cough or a "yes" doesn't.
const TALK: Duration = Duration::from_millis(1_000);
/// Quicker when the last speaker has stopped.
const TALK_AFTER_SILENCE: Duration = Duration::from_millis(400);
const SILENCE: Duration = Duration::from_millis(1_200);
/// Cutting more often than this is tiring to watch.
const HOLD: Duration = Duration::from_millis(2_500);
/// How long to wait for the next speaker's picture before cutting to them anyway.
const PICTURE_WAIT: Duration = Duration::from_millis(1_500);

pub struct Track {
    pub key: u32,
    pub kind: TrackKind,
    pub source: TrackSource,
    pub muted: bool,
}

pub struct Member {
    pub identity: String,
    pub name: String,
    pub role: Role,
    pub tracks: Vec<Track>,
}

impl Member {
    /// The track to show, if it has a picture right now.
    fn video(&self, what: What) -> Option<&Track> {
        let source = match what {
            What::Camera => TrackSource::Camera,
            What::Screen => TrackSource::ScreenShare,
        };
        self.tracks.iter().find(|t| t.source == source && !t.muted)
    }
}

pub struct Scene {
    layout: Layout,
    exclude: Vec<String>,
    stage_only: bool,
    show_camera_off: bool,
    members: Vec<Member>,
    spotlight: Option<String>,
    /// Loudest first.
    talking: Vec<String>,
    active: Option<String>,
    active_heard: Instant,
    switched: Option<Instant>,
    candidate: Option<(String, Instant)>,
    /// Chosen as the next speaker, waiting for a picture.
    next: Option<(String, Instant)>,
}

/// A tile together with whose picture belongs in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shot {
    pub tile: Tile,
    pub identity: String,
    pub name: String,
    /// `None` shows an avatar.
    pub track: Option<u32>,
}

impl Scene {
    pub fn new(o: &RecordingOptions, now: Instant) -> Self {
        Self {
            layout: o.layout.clone(),
            exclude: o.exclude.clone(),
            stage_only: o.stage_only,
            show_camera_off: o.show_camera_off,
            members: vec![],
            spotlight: None,
            talking: vec![],
            active: None,
            active_heard: now,
            switched: None,
            candidate: None,
            next: None,
        }
    }

    pub fn set_layout(&mut self, layout: Layout) {
        self.layout = layout;
    }

    pub fn upsert(&mut self, p: ParticipantInfo) {
        if self.exclude.contains(&p.identity) {
            return;
        }
        match self.members.iter_mut().find(|m| m.identity == p.identity) {
            Some(m) => (m.name, m.role) = (p.name, p.role),
            None => self.members.push(Member {
                identity: p.identity,
                name: p.name,
                role: p.role,
                tracks: vec![],
            }),
        }
    }

    pub fn remove(&mut self, identity: &str) {
        self.members.retain(|m| m.identity != identity);
        self.talking.retain(|t| t != identity);
        for slot in [&mut self.candidate, &mut self.next] {
            slot.take_if(|(who, _)| who == identity);
        }
        if self.active.as_deref() == Some(identity) {
            (self.active, self.switched) = (None, None);
        }
    }

    pub fn publish(&mut self, identity: &str, key: u32, t: TrackInfo) {
        if let Some(m) = self.members.iter_mut().find(|m| m.identity == identity) {
            m.tracks.push(Track { key, kind: t.kind, source: t.source, muted: t.muted });
        }
    }

    pub fn unpublish(&mut self, key: u32) {
        for m in &mut self.members {
            m.tracks.retain(|t| t.key != key);
        }
    }

    pub fn mute(&mut self, key: u32, muted: bool) {
        if let Some(t) = self.members.iter_mut().flat_map(|m| &mut m.tracks).find(|t| t.key == key) {
            t.muted = muted;
        }
    }

    pub fn spotlight(&mut self, identity: Option<String>) {
        self.spotlight = identity;
    }

    pub fn speakers(&mut self, list: Vec<(String, f32)>) {
        self.talking = list
            .into_iter()
            .map(|(who, _)| who)
            .filter(|who| self.on_stage().any(|m| m.identity == *who))
            .collect();
    }

    /// Everyone who may be seen or heard.
    fn on_stage(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|m| !self.stage_only || m.role != Role::Attendee)
    }

    pub fn audio_tracks(&self) -> impl Iterator<Item = u32> {
        self.on_stage().flat_map(|m| &m.tracks).filter(|t| t.kind == TrackKind::Audio).map(|t| t.key)
    }

    /// Whoever talks, as shown by a highlight.
    pub fn highlighted(&self) -> Option<&str> {
        let active = self.active.as_deref()?;
        self.talking.iter().any(|t| t == active).then_some(active)
    }

    /// Decide whether to cut to someone else. `has_picture` tells whether a track can be shown
    /// at once.
    pub fn follow_speaker(&mut self, now: Instant, has_picture: impl Fn(u32) -> bool) {
        if let Some((who, since)) = self.next.clone() {
            let camera = self.member(&who).and_then(|m| m.video(What::Camera));
            if camera.is_none_or(|t| has_picture(t.key)) || now >= since + PICTURE_WAIT {
                self.active = Some(who);
                self.active_heard = now;
                self.switched = Some(now);
                (self.next, self.candidate) = (None, None);
            }
            return;
        }
        let Some(loudest) = self.talking.first() else {
            self.candidate = None;
            return;
        };
        if self.active.as_ref().is_some_and(|a| self.talking.contains(a)) {
            self.active_heard = now;
        }
        if self.active.as_ref() == Some(loudest) {
            self.candidate = None;
            return;
        }
        let since = match &self.candidate {
            Some((who, since)) if who == loudest => *since,
            _ => {
                self.candidate = Some((loudest.clone(), now));
                now
            }
        };
        let silent = now >= self.active_heard + SILENCE;
        let needed = if silent { TALK_AFTER_SILENCE } else { TALK };
        let held = self.switched.is_none_or(|t| now >= t + HOLD);
        if self.active.is_none() || (now >= since + needed && held) {
            self.next = Some((loudest.clone(), now));
            // The picture may be here already.
            self.follow_speaker(now, has_picture);
        }
    }

    fn member(&self, identity: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.identity == identity)
    }

    pub fn shots(&self, frame: &Frame) -> Vec<Shot> {
        self.shots_with(frame, self.active.as_deref())
    }

    /// What would be shown after the coming cut, so its picture can be requested early.
    pub fn upcoming(&self, frame: &Frame) -> Vec<Shot> {
        match &self.next {
            Some((who, _)) => self.shots_with(frame, Some(who)),
            None => vec![],
        }
    }

    fn shots_with(&self, frame: &Frame, active: Option<&str>) -> Vec<Shot> {
        let shown: Vec<&Member> = self
            .on_stage()
            .filter(|m| {
                self.show_camera_off
                    || m.video(What::Camera).is_some()
                    || m.video(What::Screen).is_some()
            })
            .collect();
        let people: Vec<Person> = shown
            .iter()
            .map(|m| Person {
                identity: m.identity.clone(),
                camera: m.video(What::Camera).is_some(),
                screen: m.video(What::Screen).is_some(),
            })
            .collect();
        let find = |id: Option<&str>| shown.iter().position(|m| Some(m.identity.as_str()) == id);
        let tiles = arrange(
            &self.layout,
            frame,
            &people,
            find(active),
            find(self.spotlight.as_deref()),
        );
        tiles
            .into_iter()
            .map(|tile| {
                let m = shown[tile.person];
                Shot {
                    identity: m.identity.clone(),
                    name: m.name.clone(),
                    track: m.video(tile.what).map(|t| t.key),
                    tile,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: Frame = Frame { width: 1920, height: 1080 };

    fn person(identity: &str, role: Role) -> ParticipantInfo {
        serde_json::from_value(serde_json::json!({
            "sid": "", "identity": identity, "name": identity, "attributes": {}, "role": role,
            "permissions": {
                "canPublish": true, "canPublishSources": [], "canSubscribe": true,
                "canPublishData": true, "canUpdateMetadata": true, "canModerate": false,
                "canRecord": false
            },
            "joinedAt": 0, "hidden": false, "tracks": []
        }))
        .unwrap()
    }

    fn camera() -> TrackInfo {
        serde_json::from_value(serde_json::json!({
            "sid": "", "kind": "video", "source": "camera", "muted": false, "layers": []
        }))
        .unwrap()
    }

    fn scene(layout: Layout, now: Instant) -> Scene {
        let o = RecordingOptions { layout, exclude: vec!["ghost".into()], ..Default::default() };
        let mut s = Scene::new(&o, now);
        for (i, who) in ["ann", "bob", "eve", "ghost"].iter().enumerate() {
            s.upsert(person(who, Role::Speaker));
            s.publish(who, i as u32, camera());
        }
        s
    }

    fn main_of(s: &Scene) -> String {
        s.shots(&HD)[0].identity.clone()
    }

    /// Lets time pass in steps of 100 ms while `who` talks. Returns who is on screen after each.
    fn talk(s: &mut Scene, now: &mut Instant, who: &[&str], ms: u64) -> Vec<String> {
        s.speakers(who.iter().map(|w| (w.to_string(), 0.5)).collect());
        (0..ms / 100)
            .map(|_| {
                *now += Duration::from_millis(100);
                s.follow_speaker(*now, |_| true);
                main_of(s)
            })
            .collect()
    }

    #[test]
    fn the_picture_follows_the_conversation_calmly() {
        let mut now = Instant::now();
        let mut s = scene(Layout::SingleSpeaker, now);
        assert_eq!(talk(&mut s, &mut now, &["bob"], 100), ["bob"]);
        talk(&mut s, &mut now, &["bob"], 5_000);
        // A short interruption changes nothing.
        assert!(talk(&mut s, &mut now, &["eve", "bob"], 800).iter().all(|w| w == "bob"));
        assert!(talk(&mut s, &mut now, &["bob"], 2_000).iter().all(|w| w == "bob"));
        // A real one does, after a second.
        let shown = talk(&mut s, &mut now, &["eve", "bob"], 2_000);
        assert_eq!(shown.iter().filter(|w| *w == "bob").count(), 10);
        // No cutting back right away, even when only bob talks now.
        let shown = talk(&mut s, &mut now, &["bob"], 3_000);
        assert!((12..=20).contains(&shown.iter().filter(|w| *w == "eve").count()), "{shown:?}");
        // Silence keeps the last speaker.
        assert!(talk(&mut s, &mut now, &[], 5_000).iter().all(|w| w == "bob"));
        assert_eq!(s.highlighted(), None);
    }

    #[test]
    fn a_cut_waits_for_the_picture() {
        let mut now = Instant::now();
        let mut s = scene(Layout::SingleSpeaker, now);
        talk(&mut s, &mut now, &["ann"], 4_000);
        s.speakers(vec![("bob".into(), 0.5)]);
        let mut waited = 0;
        while main_of(&s) == "ann" {
            now += Duration::from_millis(100);
            s.follow_speaker(now, |key| key != 1);
            waited += 100;
            assert!(waited < 5_000);
            if !s.upcoming(&HD).is_empty() {
                assert_eq!(s.upcoming(&HD)[0].track, Some(1));
            }
        }
        assert!(waited >= 1_500);
    }

    #[test]
    fn excluded_people_and_the_audience_stay_hidden() {
        let now = Instant::now();
        let mut s = scene(Layout::Grid, now);
        s.upsert(person("fan", Role::Attendee));
        let names = |s: &Scene| s.shots(&HD).into_iter().map(|x| x.identity).collect::<Vec<_>>();
        assert_eq!(names(&s), ["ann", "bob", "eve"]);
        s.speakers(vec![("ghost".into(), 1.0), ("fan".into(), 0.9)]);
        s.follow_speaker(now, |_| true);
        assert_eq!(s.active, None);
        // Brought on stage.
        s.upsert(person("fan", Role::Speaker));
        assert_eq!(names(&s), ["ann", "bob", "eve", "fan"]);
        s.remove("bob");
        assert_eq!(names(&s), ["ann", "eve", "fan"]);
    }

    #[test]
    fn a_camera_that_is_off_shows_an_avatar() {
        let mut s = scene(Layout::Grid, Instant::now());
        s.mute(1, true);
        assert_eq!(s.shots(&HD)[1].track, None);
        s.show_camera_off = false;
        assert_eq!(s.shots(&HD).len(), 2);
    }
}
