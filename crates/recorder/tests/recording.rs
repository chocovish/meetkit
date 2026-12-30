//! Records rooms with synthetic participants, then looks at the files with FFmpeg.
//!
//! Everyone has their own colour, so sampling a pixel tells who is in a tile.

#[path = "../../core/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use meetkit_bot::media::{Clip, Colour, Tone};
use meetkit_bot::{Bot, Publish};
use meetkit_core::RoomRef;
use meetkit_protocol::*;
use meetkit_recorder::{RecorderConfig, RecorderService};

const W: u32 = 640;
const H: u32 = 360;

fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn recorder(dir: &Path) -> Arc<RecorderService> {
    let config = RecorderConfig { local_root: dir.into(), ..Default::default() };
    Arc::new(RecorderService::new(config).unwrap())
}

async fn recording_server(dir: &Path) -> (Server, Arc<RecorderService>) {
    let r = recorder(dir);
    let for_node = r.clone();
    (server_with(|c| c.recorder = Some(for_node)).await, r)
}

fn flashing() -> Vec<Publish> {
    let flash = Arc::new(Clip::colour(640, 360, Colour::BLUE, true, false));
    vec![
        Publish::Video { source: TrackSource::Camera, layers: vec![flash] },
        Publish::Audio { source: TrackSource::Microphone, tone: Tone::beeps(1_000.0) },
    ]
}

/// Small, without names, so that a tile is just its colour.
fn small(layout: Layout) -> RecordingOptions {
    RecordingOptions { layout, width: W, height: H, show_names: false, ..Default::default() }
}

async fn start(room: &RoomRef, options: RecordingOptions) -> String {
    let id = room.moderate(ModerationAction::StartRecording { options }).await.unwrap().unwrap();
    until(room, &id, |i| i.status == RecordingStatus::Active).await;
    id
}

async fn until(room: &RoomRef, id: &str, ok: impl Fn(&RecordingInfo) -> bool) -> RecordingInfo {
    for _ in 0..400 {
        let all = room.recordings().await.unwrap();
        let i = all.into_iter().find(|r| r.id == id).unwrap();
        assert_ne!(i.status, RecordingStatus::Failed, "{:?}", i.error);
        if ok(&i) {
            return i;
        }
        pause(50).await;
    }
    panic!("{id} never got there");
}

/// Stop, and make the video.
async fn finish(room: &RoomRef, service: &RecorderService, id: &str) -> RecordingInfo {
    room.moderate(ModerationAction::StopRecording { recording_id: id.into() }).await.unwrap();
    let queued = until(room, id, |i| i.status == RecordingStatus::Queued).await;
    assert!(queued.files.is_empty() && queued.raw_file.is_some(), "{queued:?}");
    compose(service, &queued).await
}

async fn compose(service: &RecorderService, queued: &RecordingInfo) -> RecordingInfo {
    let job = service.take_job(queued).expect("something to do");
    let info = service.compose(&job).await.expect("nobody aborted it");
    assert_eq!((info.status, &info.error), (RecordingStatus::Complete, &None));
    assert_eq!((&info.id, info.ended_at), (&queued.id, queued.ended_at));
    info
}

fn run(program: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new(program).args(args).output().expect("FFmpeg is installed");
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {errors}");
    assert!(errors.trim().is_empty(), "{program} complained: {errors}");
    out.stdout
}

fn probe(file: &Path) -> serde_json::Value {
    let args = ["-v", "warning", "-count_frames", "-show_streams", "-show_format", "-of", "json"];
    let out = run("ffprobe", &[&args[..], &[file.to_str().unwrap()]].concat());
    serde_json::from_slice(&out).unwrap()
}

fn number(v: &serde_json::Value) -> f64 {
    v.as_str().map_or_else(|| v.as_f64().unwrap(), |s| s.parse().unwrap())
}

/// A video as raw pictures at a steady 30 a second.
struct Film(Vec<u8>, usize, usize);

impl Film {
    fn open(file: &Path) -> Self {
        Self::sized(file, W as usize, H as usize)
    }
    fn sized(file: &Path, w: usize, h: usize) -> Self {
        let f = file.to_str().unwrap();
        let args = ["-v", "warning", "-i", f, "-vf", "fps=30", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"];
        Self(run("ffmpeg", &args), w, h)
    }
    fn len(&self) -> usize {
        self.0.len() / (self.1 * self.2 * 3 / 2)
    }
    /// Average colour around a point given as fractions of the picture.
    fn at(&self, frame: usize, x: f32, y: f32) -> Colour {
        let (w, h) = (self.1, self.2);
        let p = &self.0[frame * w * h * 3 / 2..][..w * h * 3 / 2];
        let average = |start: usize, w: usize, h: usize| {
            let (cx, cy) = ((x * w as f32) as usize, (y * h as f32) as usize);
            let mut sum = 0;
            for row in cy.saturating_sub(2)..(cy + 2).min(h) {
                for col in cx.saturating_sub(2)..(cx + 2).min(w) {
                    sum += p[start + row * w + col] as usize;
                }
            }
            let n = ((cy + 2).min(h) - cy.saturating_sub(2)) * ((cx + 2).min(w) - cx.saturating_sub(2));
            (sum / n) as u8
        };
        let (y, c) = (w * h, w * h / 4);
        Colour(average(0, w, h), average(y, w / 2, h / 2), average(y + c, w / 2, h / 2))
    }
    fn middle(&self) -> usize {
        self.len() / 2
    }
    #[track_caller]
    fn expect(&self, frame: usize, points: &[(f32, f32, Colour)]) {
        for (x, y, want) in points {
            let got = self.at(frame, *x, *y);
            assert!(is_colour(got, *want), "frame {frame} at {x},{y}: {got:?}, wanted {want:?}");
        }
    }
}

/// Flashes at `x` and beeps start each second, together.
fn check_sync(path: &Path, film: &Film, x: f32, at_least: usize) {
    let white = |n: usize| film.at(n, x, 0.5).0 > 180;
    let flashes: Vec<f64> =
        (1..film.len()).filter(|&n| white(n) && !white(n - 1)).map(|n| n as f64 / 30.0).collect();
    let f = path.to_str().unwrap();
    let pcm = run("ffmpeg", &["-v", "warning", "-i", f, "-ac", "1", "-ar", "48000", "-f", "s16le", "-"]);
    let level: Vec<i32> = pcm
        .as_chunks::<{ 2 * 48 }>()
        .0
        .iter()
        .map(|ms| {
            ms.as_chunks::<2>()
                .0
                .iter()
                .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() as i32)
                .max()
                .unwrap()
        })
        .collect();
    let beeps: Vec<f64> = (300..level.len())
        .filter(|&n| level[n] > 3_000 && level[n - 300..n].iter().all(|l| *l < 3_000))
        .map(|n| n as f64 / 1_000.0)
        .collect();
    println!("flashes {flashes:?}\nbeeps {beeps:?}");
    assert!(flashes.len() >= at_least && beeps.len() >= at_least - 1);
    for f in flashes.iter().filter(|f| **f > 0.5 && **f < level.len() as f64 / 1_000.0 - 0.3) {
        let off = beeps.iter().map(|b| b - f).min_by(|x, y| x.abs().total_cmp(&y.abs())).unwrap();
        // One picture lasts 33 ms, and people notice from about 45 ms.
        assert!(off.abs() < 0.045, "sound is {:.0} ms after the picture at {f}", off * 1_000.0);
    }
}

/// Three people with cameras, a red one, a green one and a blue one.
async fn trio(server: &Server, room: &str) -> [Bot; 3] {
    let a = server.join_role(room, "ann", Role::Host, vec![camera(Colour::RED)]).await;
    let b = server.join(room, "bob", vec![camera(Colour::GREEN)]).await;
    let c = server.join(room, "eve", vec![camera(Colour::BLUE)]).await;
    sees(&a, "bob", Colour::GREEN).await;
    sees(&a, "eve", Colour::BLUE).await;
    sees(&b, "ann", Colour::RED).await;
    [a, b, c]
}

#[tokio::test(flavor = "multi_thread")]
async fn every_layout_shows_the_right_people() {
    let dir = folder("layouts");
    let (server, service) = recording_server(&dir).await;
    let _people = trio(&server, "r").await;
    let slides = server.join("r", "zoe", vec![screen(Colour::YELLOW)]).await;
    let room = server.node.room("r").unwrap();

    use Colour as C;
    let tile = |x, y, width, height, content| CustomTile { x, y, width, height, content, fit: Fit::Cover };
    let custom = Layout::Custom {
        tiles: vec![
            tile(0.0, 0.0, 0.5, 1.0, TileContent::Participant { identity: "eve".into() }),
            tile(0.5, 0.0, 0.5, 0.5, TileContent::ScreenShare),
            tile(0.5, 0.5, 0.5, 0.5, TileContent::Index { index: 0 }),
        ],
    };
    let with_slides = [
        (Layout::Presentation { presenter: PresenterPosition::BottomRight }, vec![(0.3, 0.5, C::YELLOW)]),
        (Layout::SingleSpeaker, vec![(0.5, 0.5, C::YELLOW), (0.95, 0.9, C::YELLOW)]),
        (Layout::Pinned { identity: "bob".into() }, vec![(0.1, 0.1, C::GREEN), (0.9, 0.9, C::GREEN)]),
        (custom, vec![(0.25, 0.5, C::BLUE), (0.75, 0.25, C::YELLOW), (0.75, 0.75, C::RED)]),
        (
            Layout::SideBySide { left: Some("eve".into()), right: Some("ann".into()) },
            vec![(0.25, 0.5, C::BLUE), (0.75, 0.5, C::RED)],
        ),
    ];
    let mut running = vec![];
    for (layout, points) in with_slides {
        running.push((start(&room, small(layout.clone())).await, layout, points));
    }
    pause(1_500).await;
    let mut done = vec![];
    for (id, layout, points) in running {
        done.push((finish(&room, &service, &id).await, layout, points));
    }
    slides.stop();
    let mut running = vec![];
    for (layout, points) in [
        (Layout::Grid, vec![(0.25, 0.25, C::RED), (0.75, 0.25, C::GREEN), (0.5, 0.75, C::BLUE)]),
        (Layout::Speaker, vec![(0.4, 0.5, C::RED)]),
    ] {
        pause(200).await;
        let options = RecordingOptions { exclude: vec!["zoe".into()], ..small(layout.clone()) };
        running.push((start(&room, options).await, layout, points));
    }
    pause(1_500).await;
    for (id, layout, points) in running {
        done.push((finish(&room, &service, &id).await, layout, points));
    }
    for (info, layout, points) in done {
        println!("{layout:?}");
        let film = Film::open(&dir.join(&info.files[0].path));
        assert!(film.len() > 30, "{} pictures", film.len());
        film.expect(film.middle(), &points);
        // From the first picture to the last, nobody is missing.
        film.expect(0, &points);
        film.expect(film.len() - 1, &points);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_file_is_an_ordinary_mp4_with_sound_and_picture_together() {
    let dir = folder("sync");
    let (server, service) = recording_server(&dir).await;
    let _a = server.join_role("r", "ann", Role::Host, flashing()).await;
    let b = server.join("r", "bob", vec![]).await;
    hears(&b, "ann").await;
    let room = server.node.room("r").unwrap();
    let options = RecordingOptions { path: Some("org/video/original.mp4".into()), ..small(Layout::Grid) };
    let id = start(&room, options).await;
    pause(8_000).await;
    let info = finish(&room, &service, &id).await;

    let path = dir.join("org/video/original.mp4");
    assert_eq!(info.files[0].path, "org/video/original.mp4");
    assert_eq!(info.files[0].size, std::fs::metadata(&path).unwrap().len());
    assert!(!dir.join("org/video/original.mp4.meetkit-part").exists());
    assert_eq!(std::fs::read_dir(dir.join("org/video")).unwrap().count(), 1);
    let p = probe(&path);
    let (v, a) = (&p["streams"][0], &p["streams"][1]);
    assert_eq!((v["codec_name"].as_str(), a["codec_name"].as_str()), (Some("h264"), Some("aac")));
    assert_eq!((v["width"].as_u64(), v["height"].as_u64()), (Some(640), Some(360)));
    assert_eq!(v["color_space"], "smpte170m");
    let (video, audio) = (number(&v["duration"]), number(&a["duration"]));
    assert!((7.9..8.8).contains(&video), "{video} s");
    assert!((video - audio).abs() < 0.06, "video {video} s, audio {audio} s");
    assert!((info.duration_ms as f64 / 1_000.0 - video).abs() < 0.05);

    check_sync(&path, &Film::open(&path), 0.25, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_recording_follows_whoever_talks() {
    let dir = folder("speaker");
    let (server, service) = recording_server(&dir).await;
    let a = server.join_role("r", "ann", Role::Host, vec![camera(Colour::RED), mic()]).await;
    let b = server.join("r", "bob", vec![camera(Colour::GREEN), mic()]).await;
    hears(&a, "bob").await;
    hears(&b, "ann").await;
    let sid = |other: &Bot, who| other.state(|s| s.sid(who, TrackSource::Microphone)).unwrap();
    let (mic_a, mic_b) = (sid(&b, "ann"), sid(&a, "bob"));
    let mute = |bot: &Bot, sid: &str, muted| {
        bot.send(ClientMessage::SetMuted { sid: sid.into(), muted });
    };
    mute(&b, &mic_b, true);
    pause(1_500).await;
    let room = server.node.room("r").unwrap();
    let id = start(&room, small(Layout::SingleSpeaker)).await;
    pause(3_000).await;
    mute(&a, &mic_a, true);
    mute(&b, &mic_b, false);
    pause(4_000).await;
    let film = Film::open(&dir.join(&finish(&room, &service, &id).await.files[0].path));
    let who = |n| {
        let c = film.at(n, 0.5, 0.5);
        match (is_colour(c, Colour::RED), is_colour(c, Colour::GREEN)) {
            (true, _) => "ann",
            (_, true) => "bob",
            _ => panic!("picture {n} shows {c:?}"),
        }
    };
    let cuts: Vec<(usize, &str)> =
        (1..film.len()).filter(|&n| who(n) != who(n - 1)).map(|n| (n, who(n))).collect();
    println!("{cuts:?} of {}", film.len());
    assert_eq!(who(0), "ann");
    // Exactly one cut, not long after the other person starts, without a gap between.
    assert_eq!(cuts.len(), 1);
    assert!((90..150).contains(&cuts[0].0));
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_layout_changes_and_people_coming_and_going() {
    let dir = folder("changes");
    let (server, service) = recording_server(&dir).await;
    let people = trio(&server, "r").await;
    let room = server.node.room("r").unwrap();
    let id = start(&room, small(Layout::Pinned { identity: "ann".into() })).await;
    pause(1_500).await;
    let layout = Layout::Pinned { identity: "bob".into() };
    let action = ModerationAction::SetRecordingLayout { recording_id: id.clone(), layout };
    room.moderate(action).await.unwrap();
    pause(1_500).await;
    let hold = |paused| ModerationAction::PauseRecording { recording_id: id.clone(), paused };
    room.moderate(hold(true)).await.unwrap();
    until(&room, &id, |i| i.status == RecordingStatus::Paused).await;
    pause(3_000).await;
    room.moderate(hold(false)).await.unwrap();
    until(&room, &id, |i| i.status == RecordingStatus::Active).await;
    let action = ModerationAction::SetRecordingLayout { recording_id: id.clone(), layout: Layout::Grid };
    room.moderate(action).await.unwrap();
    pause(1_500).await;
    people[1].stop();
    pause(5_000).await;
    let info = finish(&room, &service, &id).await;
    let path = dir.join(&info.files[0].path);
    let film = Film::open(&path);
    println!("{} pictures", film.len());
    // The three seconds of pause are not in the file.
    assert!((9.0..11.0).contains(&(film.len() as f64 / 30.0)), "{}", film.len());
    film.expect(20, &[(0.5, 0.5, Colour::RED)]);
    // Nobody turns into an avatar around the pause.
    let blank =
        |n: &usize| [Colour::RED, Colour::GREEN].iter().all(|c| !is_colour(film.at(*n, 0.25, 0.3), *c));
    assert_eq!((0..150).filter(blank).collect::<Vec<_>>(), [0usize; 0]);
    film.expect(80, &[(0.5, 0.5, Colour::GREEN)]);
    // Bob left without a word, so he counts as gone after three seconds.
    film.expect(film.len() - 1, &[(0.25, 0.5, Colour::RED), (0.75, 0.5, Colour::BLUE)]);
    let p = probe(&path);
    let ends = [0, 1].map(|i| number(&p["streams"][i]["duration"]));
    assert!((ends[0] - ends[1]).abs() < 0.025, "{ends:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn names_avatars_logo_and_an_ending_room() {
    let dir = folder("names");
    let (mut server, service) = recording_server(&dir).await;
    let _a = server.join_role("r", "ann", Role::Host, vec![camera(Colour::BLUE)]).await;
    let _b = server.join("r", "प्रिया", vec![mic()]).await;
    let room = server.node.room("r").unwrap();
    // A solid red logo.
    let mut png = vec![];
    let red = image::RgbImage::from_pixel(80, 40, image::Rgb([255, 0, 0]));
    red.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    use base64::Engine;
    let bad = RecordingOptions { logo: Some("missing.png".into()), ..small(Layout::Grid) };
    assert!(room.moderate(ModerationAction::StartRecording { options: bad }).await.is_err());
    let logo = Some(base64::engine::general_purpose::STANDARD.encode(png));
    let options = RecordingOptions { show_names: true, logo, ..small(Layout::Grid) };
    let id = start(&room, options).await;
    pause(2_000).await;
    room.moderate(ModerationAction::End).await.unwrap();
    let ended = loop {
        let event = tokio::time::timeout(Duration::from_secs(10), server.webhooks.recv()).await;
        let e = event.expect("a webhook in time").unwrap();
        if e.event == WebhookKind::RecordingQueued {
            break e.recording.unwrap();
        }
    };
    assert_eq!((&ended.id, ended.status), (&id, RecordingStatus::Queued));
    let ended = compose(&service, &ended).await;
    let path = dir.join(&ended.files[0].path);
    let film = Film::open(&path);
    film.expect(film.middle(), &[(0.25, 0.5, Colour::BLUE)]);
    let logo = film.at(film.middle(), 0.92, 0.07);
    assert!(is_colour(logo, Colour::RED), "{logo:?}");
    // The avatar is brighter than the tile it sits in.
    assert!(film.at(film.middle(), 0.75, 0.42).0 > film.at(film.middle(), 0.55, 0.3).0 + 15);
    let shot = dir.join("shot.png");
    let args = ["-v", "error", "-y", "-ss", "1", "-i", path.to_str().unwrap(), "-frames:v", "1"];
    run("ffmpeg", &[&args[..], &[shot.to_str().unwrap()]].concat());
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_only() {
    let dir = folder("sound");
    let (server, service) = recording_server(&dir).await;
    let a = server.join_role("r", "ann", Role::Host, vec![mic()]).await;
    let b = server.join("r", "bob", vec![mic(), camera(Colour::RED)]).await;
    hears(&a, "bob").await;
    hears(&b, "ann").await;
    let room = server.node.room("r").unwrap();
    let options = RecordingOptions { audio_only: true, ..small(Layout::Grid) };
    let id = start(&room, options).await;
    pause(3_000).await;
    let info = finish(&room, &service, &id).await;
    assert!(info.files[0].path.ends_with(".m4a"));
    let p = probe(&dir.join(&info.files[0].path));
    assert_eq!(p["streams"].as_array().unwrap().len(), 1);
    assert_eq!(p["streams"][0]["codec_name"], "aac");
    assert!((2.9..3.8).contains(&number(&p["format"]["duration"])), "{p}");
}

#[tokio::test(flavor = "multi_thread")]
async fn source_mode_copies_the_original_video() {
    let dir = folder("source");
    let (server, service) = recording_server(&dir).await;
    let a = server.join_role("r", "ann", Role::Host, flashing()).await;
    let b = server.join("r", "bob", vec![camera(Colour::RED)]).await;
    hears(&b, "ann").await;
    let room = server.node.room("r").unwrap();
    let options = RecordingOptions {
        mode: RecordingMode::Source,
        identity: Some("ann".into()),
        width: 1280,
        height: 720,
        show_names: false,
        ..Default::default()
    };
    let id = start(&room, options).await;
    pause(5_000).await;
    let sid = b.state(|s| s.sid("ann", TrackSource::Camera)).unwrap();
    a.send(ClientMessage::SetMuted { sid: sid.clone(), muted: true });
    pause(2_000).await;
    a.send(ClientMessage::SetMuted { sid, muted: false });
    pause(3_000).await;
    let path = dir.join(&finish(&room, &service, &id).await.files[0].path);

    // Exactly what the browser sent, bit by bit.
    let f = path.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-i",
        f,
        "-map",
        "0:v",
        "-c",
        "copy",
        "-t",
        "3",
        "-bsf:v",
        "h264_mp4toannexb",
        "-f",
        "h264",
        "-",
    ];
    let bits = run("ffmpeg", &args);
    let Publish::Video { layers, .. } = &flashing()[0] else { unreachable!() };
    let slices = |data: &[u8]| -> Vec<Vec<u8>> {
        let units = data.split(|b| *b == 1).filter(|u| matches!(u.first(), Some(0x65)));
        units.map(|u| u[..u.len().min(40)].to_vec()).collect()
    };
    let known: Vec<_> = layers[0].frames.iter().flat_map(|f| slices(f)).collect();
    let copied = slices(&bits);
    assert!(copied.len() > 60);
    let other: Vec<_> = (0..copied.len()).filter(|i| !known.contains(&copied[*i])).collect();
    assert!(other.is_empty(), "{other:?} of {} were encoded again", copied.len());

    // Players scale the avatar and the camera to one size. So does FFmpeg here.
    let film = Film::sized(&path, 640, 360);
    println!("{} pictures", film.len());
    let dark = |n: usize| film.at(n, 0.1, 0.1).0 < 60 && !is_colour(film.at(n, 0.1, 0.1), Colour::BLUE);
    let off = (0..film.len()).filter(|n| dark(*n)).count();
    assert!((45..75).contains(&off), "camera off for {off} pictures");
    // The recording may end during a flash, which is white for three pictures.
    let last = (0..film.len()).rev().find(|n| film.at(*n, 0.1, 0.1).0 < 180).unwrap();
    assert!(film.len() - last <= 4, "white from {last} to {}", film.len());
    film.expect(last, &[(0.1, 0.1, Colour::BLUE), (0.9, 0.9, Colour::BLUE)]);
    check_sync(&path, &film, 0.5, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raw_recording_can_be_rendered_in_any_way() {
    let dir = folder("raw");
    let service = recorder(&dir);
    let for_node = service.clone();
    let server = server_with(|c| c.recorder = Some(for_node)).await;
    let a = server.join_role("r", "ann", Role::Host, flashing()).await;
    let b = server.join("r", "bob", vec![camera(Colour::RED)]).await;
    hears(&b, "ann").await;
    sees(&a, "bob", Colour::RED).await;
    let room = server.node.room("r").unwrap();
    let options =
        RecordingOptions { mode: RecordingMode::Raw, path: Some("talk.mkraw".into()), ..Default::default() };
    let id = start(&room, options).await;
    pause(3_500).await;
    let hold = |paused| ModerationAction::PauseRecording { recording_id: id.clone(), paused };
    room.moderate(hold(true)).await.unwrap();
    pause(2_000).await;
    room.moderate(hold(false)).await.unwrap();
    pause(3_500).await;
    room.moderate(ModerationAction::StopRecording { recording_id: id.clone() }).await.unwrap();
    let info = until(&room, &id, |i| i.status == RecordingStatus::Complete).await;
    assert!(service.take_job(&info).is_none());
    assert_eq!(info.files[0].size, std::fs::metadata(dir.join("talk.mkraw")).unwrap().len());
    assert!((6_900..7_600).contains(&info.duration_ms), "{}", info.duration_ms);

    let render = |name: &str, options: RecordingOptions| {
        let options = RecordingOptions { path: Some(format!("{name}.mp4")), ..options };
        let job = service.job(name.into(), "r".into(), "talk.mkraw", options).unwrap();
        let service = service.clone();
        async move { service.compose(&job).await.unwrap() }
    };
    let began = std::time::Instant::now();
    let solo = RecordingOptions {
        mode: RecordingMode::Source,
        identity: Some("ann".into()),
        solo_audio: true,
        ..small(Layout::Grid)
    };
    let (grid, bob, ann) = tokio::join!(
        render("grid", small(Layout::Grid)),
        render("bob", small(Layout::Pinned { identity: "bob".into() })),
        render("ann", solo),
    );
    for done in [grid, bob, ann] {
        assert_eq!((done.status, done.error), (RecordingStatus::Complete, None));
        assert!((6_500..7_700).contains(&done.duration_ms), "{}", done.duration_ms);
    }
    println!("rendered 3 x 7 s in {:?}", began.elapsed());
    assert!(service.composing("grid").is_none());
    let film = Film::open(&dir.join("grid.mp4"));
    film.expect(film.len() - 1, &[(0.75, 0.5, Colour::RED)]);
    check_sync(&dir.join("grid.mp4"), &film, 0.25, 5);
    let film = Film::open(&dir.join("bob.mp4"));
    // Not even around the pause is there a picture without him.
    (0..film.len()).for_each(|n| film.expect(n, &[(0.5, 0.5, Colour::RED)]));
    check_sync(&dir.join("ann.mp4"), &Film::open(&dir.join("ann.mp4")), 0.5, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_outlives_its_process_and_cleans_up_after_itself() {
    let dir = folder("jobs");
    let (server, service) = recording_server(&dir).await;
    let _a = server.join_role("r", "ann", Role::Host, vec![camera(Colour::RED)]).await;
    let room = server.node.room("r").unwrap();
    let options = RecordingOptions { raw_path: Some("raw/{id}.mkraw".into()), ..small(Layout::Grid) };
    let id = start(&room, options).await;
    let file = dir.join(format!(".meetkit/jobs/{id}.json"));
    pause(4_000).await;
    assert!(file.exists());
    room.moderate(ModerationAction::StopRecording { recording_id: id.clone() }).await.unwrap();
    let queued = until(&room, &id, |i| i.status == RecordingStatus::Queued).await;
    let job = service.take_job(&queued).unwrap();
    assert!(service.save_job(&job).await);
    let raw = dir.join(format!("raw/{id}.mkraw"));
    assert!(raw.exists());

    // Stopped in the middle, it leaves nothing but the raw recording.
    let theirs = service.clone();
    let half = tokio::spawn({
        let job = job.clone();
        async move { theirs.compose(&job).await }
    });
    while service.composing(&id).is_none() {
        tokio::task::yield_now().await;
    }
    service.abort(&id);
    assert!(half.await.unwrap().is_none());
    let video = dir.join(job.options.path.as_ref().unwrap());
    assert!(!video.exists() && raw.exists());
    assert_eq!(std::fs::read_dir(video.parent().unwrap()).unwrap().count(), 0);

    // While its process lives, a job is left alone.
    let next = recorder(&dir);
    assert!(next.recover().await.jobs.is_empty());
    service.release_jobs().await;
    let mut found = next.recover().await;
    assert!(found.ended.is_empty());
    let job = found.jobs.pop().expect("the job");
    assert_eq!((&job.info.id, job.info.status), (&id, RecordingStatus::Queued));
    assert!(next.recover().await.jobs.is_empty());

    let info = next.compose(&job).await.unwrap();
    assert_eq!((info.status, info.raw_file), (RecordingStatus::Complete, None));
    next.delete_source(&job).await;
    next.forget_job(&id).await;
    assert!(video.exists() && !raw.exists() && !file.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_that_cannot_be_made_leaves_the_raw_recording() {
    let dir = folder("broken");
    let service = recorder(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("talk.mkraw"), b"not a recording").unwrap();
    let mut job = service.job("x".into(), "r".into(), "talk.mkraw", small(Layout::Grid)).unwrap();
    job.delete_source = true;
    let info = service.compose(&job).await.unwrap();
    assert_eq!(info.status, RecordingStatus::Failed);
    assert!(info.error.is_some() && info.files.is_empty());
    assert!(dir.join("talk.mkraw").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn viewers_can_watch_the_stream_instead_of_connecting() {
    let (server, _service) = recording_server(&folder("delivery")).await;
    let hls = RecordingOptions { file: false, ..small(Layout::Grid) };
    let config = RoomConfig {
        kind: RoomKind::Webinar,
        start_backstage: false,
        hls: Some(hls),
        hls_after: 1,
        ..Default::default()
    };
    server.node.create_room("w", config).await.unwrap();
    let ann = server.join_role("w", "ann", Role::Host, vec![camera(Colour::BLUE)]).await;
    let bob = server.join_role("w", "bob", Role::Attendee, vec![]).await;
    sees(&bob, "ann", Colour::BLUE).await;
    let eve = server.join_role("w", "eve", Role::Attendee, vec![]).await;
    let how = |b: &Bot| b.state(|s| s.joined.as_ref().map(|j| j.delivery));
    eve.wait("a place", |s| s.joined.clone()).await.unwrap();
    assert_eq!((how(&bob), how(&eve)), (Some(Delivery::Webrtc), Some(Delivery::Hls)));
    let ask = |b: &Bot, delivery| b.send(ClientMessage::SetDelivery { delivery });

    // Full, until bob makes room.
    ask(&eve, Delivery::Webrtc);
    pause(1_000).await;
    assert!(eve.state(|s| s.from("ann", TrackSource::Camera).is_none_or(|t| t.picture.is_none())));
    ask(&bob, Delivery::Hls);
    pause(200).await;
    ask(&eve, Delivery::Webrtc);
    sees(&eve, "ann", Colour::BLUE).await;

    // Coming on stage brings bob back, whatever the limit says.
    let role = ModerationAction::SetRole { identity: "bob".into(), role: Role::Speaker };
    let frames = bob.state(|s| s.from("ann", TrackSource::Camera).map(|t| t.frames));
    ann.send(ClientMessage::Moderate { action: role });
    bob.wait("the host again", |s| {
        (s.from("ann", TrackSource::Camera).map(|t| t.frames) > frames).then_some(())
    })
    .await
    .unwrap();
}
