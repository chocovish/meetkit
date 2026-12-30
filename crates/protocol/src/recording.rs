//! Recording options and status.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::room::TrackSource;

/// How a recording is arranged on screen.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "kebab-case", rename_all_fields = "camelCase")]
#[ts(optional_fields)]
pub enum Layout {
    /// Everyone in equal tiles.
    #[default]
    Grid,
    /// Current talker large, others in a strip.
    Speaker,
    /// Only the current talker, full frame.
    SingleSpeaker,
    /// One participant throughout, whoever is talking.
    Pinned { identity: String },
    /// Screen share large with the presenter beside or over it. Falls back to `speaker`
    /// while nobody is sharing.
    Presentation {
        #[serde(default)]
        #[ts(as = "Option<PresenterPosition>")]
        presenter: PresenterPosition,
    },
    /// Two people next to each other. Without identities, the first two on stage.
    SideBySide {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        right: Option<String>,
    },
    /// Tiles placed by you.
    Custom { tiles: Vec<CustomTile> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "kebab-case")]
pub enum PresenterPosition {
    #[default]
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
    /// A column to the right of the slides, so nothing is covered.
    Side,
    Hidden,
}

/// Position and size as fractions of the frame, from 0 to 1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct CustomTile {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub content: TileContent,
    #[serde(default)]
    #[ts(as = "Option<Fit>")]
    pub fit: Fit,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum TileContent {
    Participant {
        identity: String,
    },
    ActiveSpeaker,
    ScreenShare,
    /// The nth participant (from 0) not already shown in another tile.
    Index {
        index: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// Fill the tile and crop the edges.
    #[default]
    Cover,
    /// Show the whole picture with bars.
    Contain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum RecordingMode {
    /// Stored as it was sent, and composed into an MP4 once the recording has ended.
    #[default]
    #[serde(alias = "live")]
    Composed,
    /// Copies one participant's own H.264 into an MP4 without re-encoding it. While their camera
    /// is off, or if their browser only sends VP8, it is composed like `composed`.
    Source,
    /// Only stores everything as it was sent. Render any layout from it later.
    Raw,
}

/// Where files go. Unset fields come from the server's own configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "kebab-case", rename_all_fields = "camelCase")]
#[ts(optional_fields)]
pub enum StorageTarget {
    /// A path under the server's recording directory.
    Local,
    /// Any S3-compatible service: AWS, R2, MinIO, Bunny Storage.
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
        #[serde(default = "yes")]
        #[ts(as = "Option<bool>")]
        path_style: bool,
    },
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
#[ts(optional_fields)]
pub struct RecordingOptions {
    #[ts(as = "Option<RecordingMode>")]
    pub mode: RecordingMode,
    #[ts(as = "Option<Layout>")]
    pub layout: Layout,
    /// Object key or path, e.g. `videos/org/video/original.mp4`. Placeholders: `{room}`,
    /// `{time}`, `{id}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Where what was sent is stored until the MP4 is made from it. Defaults to
    /// `raw/{room}/{time}-{id}.mkraw`. In `raw` mode this is what `path` is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_path: Option<String>,
    /// Don't delete that file once the MP4 is stored, so that other layouts can be made from it.
    #[ts(as = "Option<bool>")]
    pub keep_raw: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageTarget>,
    /// Where to send this recording's events. Without it they go where the room's go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    #[ts(as = "Option<u32>")]
    pub width: u32,
    #[ts(as = "Option<u32>")]
    pub height: u32,
    #[ts(as = "Option<u32>")]
    pub fps: u32,
    /// Bits per second. 0 picks a value for the size and frame rate.
    #[ts(as = "Option<u32>")]
    pub video_bitrate: u32,
    #[ts(as = "Option<u32>")]
    pub audio_bitrate: u32,
    /// M4A with no video track.
    #[ts(as = "Option<bool>")]
    pub audio_only: bool,
    #[ts(as = "Option<bool>")]
    pub show_names: bool,
    /// Show a tile with initials when a camera is off.
    #[ts(as = "Option<bool>")]
    pub show_camera_off: bool,
    /// Leave out webinar attendees who are not on stage.
    #[ts(as = "Option<bool>")]
    pub stage_only: bool,
    /// Identities never shown or heard.
    #[ts(as = "Option<Vec<String>>")]
    pub exclude: Vec<String>,
    /// `#rrggbb`.
    #[ts(as = "Option<String>")]
    pub background: String,
    /// PNG or JPEG drawn in the top right corner: base64, or a path under the asset directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    /// Stop after this many seconds. 0 means no limit.
    #[ts(as = "Option<u32>")]
    pub max_duration: u32,
    /// Participant to record in `source` mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Leave out everyone's sound but that of `identity`.
    #[ts(as = "Option<bool>")]
    pub solo_audio: bool,
    /// Track to record in `source` mode. Defaults to the camera.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<TrackSource>,
    /// Publish a live HLS stream, composed while the meeting runs. Needs `file: false`: to have a
    /// file too, start a second recording.
    #[ts(as = "Option<bool>")]
    pub hls: bool,
    /// Make a file. Turn off for HLS.
    #[ts(as = "Option<bool>")]
    pub file: bool,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            mode: RecordingMode::Composed,
            layout: Layout::Grid,
            path: None,
            raw_path: None,
            keep_raw: false,
            storage: None,
            webhook_url: None,
            width: 1920,
            height: 1080,
            fps: 30,
            video_bitrate: 0,
            audio_bitrate: 128_000,
            audio_only: false,
            show_names: true,
            show_camera_off: true,
            stage_only: true,
            exclude: vec![],
            background: "#111418".into(),
            logo: None,
            max_duration: 0,
            identity: None,
            solo_audio: false,
            source: None,
            hls: false,
            file: true,
        }
    }
}

impl RecordingOptions {
    pub fn validate(&self) -> Result<(), String> {
        let even = |v: u32| v.is_multiple_of(2);
        if !self.audio_only {
            if !(160..=3840).contains(&self.width) || !(160..=3840).contains(&self.height) {
                return Err("width and height must be between 160 and 3840".into());
            }
            if !even(self.width) || !even(self.height) {
                return Err("width and height must be even".into());
            }
            if !(5..=60).contains(&self.fps) {
                return Err("fps must be between 5 and 60".into());
            }
        }
        if !(16_000..=320_000).contains(&self.audio_bitrate) {
            return Err("audioBitrate must be between 16000 and 320000".into());
        }
        if !self.file && !self.hls {
            return Err("turn on at least one of file and hls".into());
        }
        if self.mode == RecordingMode::Source && self.identity.is_none() {
            return Err("source mode needs an identity".into());
        }
        if self.solo_audio && self.identity.is_none() {
            return Err("soloAudio needs an identity".into());
        }
        if self.mode != RecordingMode::Composed && self.hls {
            return Err("hls can't be combined with a mode".into());
        }
        if self.hls && self.file {
            return Err("hls needs file: false. Start a second recording for the file".into());
        }
        if self.mode == RecordingMode::Raw && self.raw_path.is_some() {
            return Err("in raw mode, path says where the file goes".into());
        }
        if self.audio_only && self.hls {
            return Err("hls needs video".into());
        }
        if parse_color(&self.background).is_none() {
            return Err("background must look like #rrggbb".into());
        }
        for path in [&self.path, &self.raw_path].into_iter().flatten() {
            validate_path(path)?;
        }
        if let Some(url) = &self.webhook_url {
            validate_webhook_url(url)?;
        }
        if let Layout::Custom { tiles } = &self.layout {
            if tiles.is_empty() || tiles.len() > 50 {
                return Err("a custom layout needs 1 to 50 tiles".into());
            }
            let unit = |v: f32| (0.0..=1.0).contains(&v);
            for t in tiles {
                if !(unit(t.x) && unit(t.y) && t.width > 0.0 && t.height > 0.0)
                    || t.x + t.width > 1.001
                    || t.y + t.height > 1.001
                {
                    return Err("custom tiles must lie within 0 to 1".into());
                }
            }
        }
        Ok(())
    }

    /// Requested bitrate, or a sensible one for the frame size.
    pub fn effective_video_bitrate(&self) -> u32 {
        if self.video_bitrate > 0 {
            return self.video_bitrate;
        }
        // About 0.07 bits per pixel: roughly 4.4 Mbps at 1080p30 and 2 Mbps at 720p30.
        let pixels = self.width as f64 * self.height as f64 * self.fps as f64;
        (pixels * 0.07) as u32
    }
}

/// Reject paths that could escape the recording directory or bucket prefix.
pub fn validate_path(path: &str) -> Result<(), String> {
    let bad = path.is_empty()
        || path.len() > 900
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(char::is_control)
        || path.split('/').any(|p| p.is_empty() || p == "." || p == "..");
    if bad { Err(format!("invalid path {path:?}")) } else { Ok(()) }
}

pub fn validate_webhook_url(url: &str) -> Result<(), String> {
    let host = url.strip_prefix("https://").or(url.strip_prefix("http://"));
    let good = host.is_some_and(|h| !h.is_empty() && !h.starts_with('/'))
        && url.len() <= 2_000
        && !url.chars().any(|c| c.is_whitespace() || c.is_control());
    if good { Ok(()) } else { Err("webhookUrl must start with https:// or http://".into()) }
}

pub fn parse_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let at = |i| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([at(0)?, at(2)?, at(4)?])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum RecordingStatus {
    Starting,
    Active,
    Paused,
    /// Finishing the upload.
    Ending,
    /// Everything is stored. The MP4 has yet to be made from it.
    Queued,
    /// The MP4 is being made.
    Composing,
    Complete,
    Failed,
}

impl RecordingStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Complete | Self::Failed)
    }
    /// Nothing is being recorded any more, though the file may not be ready.
    pub fn is_over(self) -> bool {
        self.is_finished() || matches!(self, Self::Queued | Self::Composing)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields)]
pub struct RecordingInfo {
    pub id: String,
    pub room: String,
    pub mode: RecordingMode,
    pub status: RecordingStatus,
    #[ts(type = "number")]
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number")]
    pub ended_at: Option<u64>,
    /// Recorded milliseconds, not counting pauses.
    #[ts(type = "number")]
    pub duration_ms: u64,
    pub files: Vec<RecordingFile>,
    /// While `composing`: how much of the work is done, from 0 to 99 percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u32>,
    /// What the MP4 is made from, as long as it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_file: Option<RecordingFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RecordingFile {
    /// Object key or path that was written.
    pub path: String,
    #[ts(type = "number")]
    pub size: u64,
    #[ts(type = "number")]
    pub duration_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_json_is_a_valid_grid_recording() {
        let o: RecordingOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(o.layout, Layout::Grid);
        o.validate().unwrap();
        assert!((4_000_000..5_000_000).contains(&o.effective_video_bitrate()));
    }

    #[test]
    fn layouts_parse() {
        let parse = |s: &str| serde_json::from_str::<Layout>(s).unwrap();
        assert_eq!(parse(r#"{"type":"single-speaker"}"#), Layout::SingleSpeaker);
        assert_eq!(
            parse(r#"{"type":"presentation"}"#),
            Layout::Presentation { presenter: PresenterPosition::BottomRight }
        );
        assert_eq!(
            parse(r#"{"type":"side-by-side","left":"a"}"#),
            Layout::SideBySide { left: Some("a".into()), right: None }
        );
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        for p in ["../x", "a/../b", "/etc/x", "a//b", "C:/x", "a\\b", "", "a/./b", "a\nb"] {
            assert!(validate_path(p).is_err(), "{p:?}");
        }
        validate_path("videos/org/video/original.mp4").unwrap();
    }

    #[test]
    fn bad_options_are_rejected() {
        let check = |f: fn(&mut RecordingOptions)| {
            let mut o = RecordingOptions::default();
            f(&mut o);
            assert!(o.validate().is_err());
        };
        check(|o| o.width = 1921);
        check(|o| o.fps = 0);
        check(|o| o.background = "red".into());
        check(|o| o.file = false);
        check(|o| o.mode = RecordingMode::Source);
        check(|o| o.layout = Layout::Custom { tiles: vec![] });
        check(|o| o.hls = true);
        check(|o| o.raw_path = Some("../x".into()));
        check(|o| (o.mode, o.raw_path) = (RecordingMode::Raw, Some("x".into())));
    }

    #[test]
    fn the_old_name_of_the_usual_mode_still_works() {
        let o: RecordingOptions = serde_json::from_str(r#"{"mode":"live"}"#).unwrap();
        assert_eq!(o.mode, RecordingMode::Composed);
        assert_eq!(serde_json::to_value(o).unwrap()["mode"], "composed");
    }
}
