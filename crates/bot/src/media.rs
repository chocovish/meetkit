//! Synthetic camera and microphone.
//!
//! Every second the picture flashes white while the microphone beeps, so tests can check that
//! sound and picture stay together. Clips are encoded once and looped to keep load tests cheap.

use std::f32::consts::TAU;
use std::sync::Arc;

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode,
    SpsPpsStrategy, UsageType,
};
use openh264::formats::YUVSlices;

pub const FPS: u32 = 30;
/// Frames that are white at the start of each second.
pub const FLASH_FRAMES: u32 = 3;

/// A colour in limited-range YUV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour(pub u8, pub u8, pub u8);

impl Colour {
    pub const RED: Self = Self(81, 90, 240);
    pub const GREEN: Self = Self(145, 54, 34);
    pub const BLUE: Self = Self(41, 240, 110);
    pub const YELLOW: Self = Self(210, 16, 146);
    pub const MAGENTA: Self = Self(106, 202, 222);
    pub const CYAN: Self = Self(170, 166, 16);
    pub const WHITE: Self = Self(235, 128, 128);
    pub const ALL: [Self; 6] =
        [Self::RED, Self::GREEN, Self::BLUE, Self::YELLOW, Self::MAGENTA, Self::CYAN];
}

/// One second of encoded H.264, starting with a keyframe.
pub struct Clip {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<Arc<[u8]>>,
    /// Every frame is a keyframe.
    pub intra_only: bool,
}

impl Clip {
    /// `flash` makes every frame a keyframe, so playback can start anywhere. `busy` adds moving detail, so decoding
    /// costs about as much as real video.
    pub fn colour(width: u32, height: u32, colour: Colour, flash: bool, busy: bool) -> Self {
        let (w, h) = (width as usize, height as usize);
        let bitrate = (width * height * 2).clamp(80_000, 2_500_000);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(FPS as f32))
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Low)
            .intra_frame_period(IntraFramePeriod::from_num_frames(if flash { 1 } else { FPS }))
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .skip_frames(false)
            .num_threads(1);
        let mut encoder =
            Encoder::with_api_config(OpenH264API::from_source(), config).expect("encoder");
        let mut y = vec![0u8; w * h];
        let mut u = vec![0u8; w * h / 4];
        let mut v = vec![0u8; w * h / 4];
        let frames = (0..FPS).map(|n| {
            let c = if flash && n < FLASH_FRAMES { Colour::WHITE } else { colour };
            y.fill(c.0);
            u.fill(c.1);
            v.fill(c.2);
            if busy {
                for (row, line) in y.chunks_exact_mut(w).enumerate() {
                    for (col, p) in line.iter_mut().enumerate().step_by(2) {
                        let wave = (col + n as usize * 4) ^ (row + n as usize * 2);
                        *p = p.wrapping_add((wave & 31) as u8).clamp(16, 235);
                    }
                }
            }
            let source = YUVSlices::new((&y, &u, &v), (w, h), (w, w / 2, w / 2));
            encoder.encode(&source).expect("encode").to_vec().into()
        });
        Self { width, height, frames: frames.collect(), intra_only: flash }
    }

    /// Clip from an H.264 Annex B file that has access unit delimiters or one slice per frame.
    pub fn from_annex_b(width: u32, height: u32, data: &[u8]) -> Self {
        let mut frames: Vec<Vec<u8>> = vec![];
        let mut pending = vec![];
        for nal in openh264::nal_units(data) {
            let start = if nal.starts_with(&[0, 0, 0, 1]) { 4 } else { 3 };
            let kind = nal[start] & 0x1f;
            let first_slice = matches!(kind, 1 | 5) && nal[start + 1] & 0x80 != 0;
            if first_slice {
                frames.push(std::mem::take(&mut pending));
            }
            match kind {
                1 | 5 => frames.last_mut().expect("a slice first").extend_from_slice(nal),
                7 | 8 => pending.extend_from_slice(nal),
                _ => {}
            }
        }
        let frames = frames.into_iter().map(Into::into).collect();
        Self { width, height, frames, intra_only: false }
    }

    pub fn is_keyframe(&self, i: usize) -> bool {
        openh264::nal_units(&self.frames[i]).any(|n| {
            let start = if n.starts_with(&[0, 0, 0, 1]) { 4 } else { 3 };
            n[start] & 0x1f == 5
        })
    }
}

/// One second of Opus: 50 packets of 20 ms.
#[derive(Clone)]
pub struct Tone(pub Arc<Vec<Arc<[u8]>>>);

impl Tone {
    /// A steady tone at `hz`.
    pub fn steady(hz: f32) -> Self {
        Self::encode(|t| (t * hz * TAU).sin() * 0.25)
    }

    /// Beeps for the first 100 ms of each second, quiet otherwise.
    pub fn beeps(hz: f32) -> Self {
        let length = FLASH_FRAMES as f32 / FPS as f32;
        Self::encode(|t| if t < length { (t * hz * TAU).sin() * 0.5 } else { 0.0 })
    }

    fn encode(sample: impl Fn(f32) -> f32) -> Self {
        use unsafe_libopus::*;
        const FRAME: usize = 960;
        let mut packets = vec![];
        // SAFETY: the encoder is created, used and destroyed here with buffers of the stated size.
        unsafe {
            let mut err = 0;
            let enc = opus_encoder_create(48_000, 1, OPUS_APPLICATION_AUDIO, &mut err);
            assert!(err == 0 && !enc.is_null());
            // Encode the loop twice and keep the second pass, so its start follows its own end.
            for n in 0..100 {
                let pcm: Vec<i16> = (0..FRAME)
                    .map(|i| {
                        let at = ((n % 50) * FRAME + i) as f32 / 48_000.0;
                        (sample(at) * 32_000.0) as i16
                    })
                    .collect();
                let mut out = vec![0u8; 1_500];
                let len = opus_encode(enc, pcm.as_ptr(), FRAME as i32, out.as_mut_ptr(), 1_500);
                assert!(len > 0);
                if n >= 50 {
                    packets.push(Arc::from(&out[..len as usize]));
                }
            }
            opus_encoder_destroy(enc);
        }
        Self(Arc::new(packets))
    }
}
