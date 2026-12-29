//! From packets to pictures.

use std::collections::BTreeMap;
use std::time::Instant;

use meetkit_core::tap::TapPacket;
use meetkit_core::{Codec, is_keyframe_start};
use meetkit_openh264::openh264;
use openh264::decoder::DecoderConfig;
use openh264::formats::YUVSource;

use crate::canvas::{BT601, ColourSpace, Picture, PictureRef};
use crate::mp4;

/// Turns one complete frame into a picture.
trait Decoder: Send {
    /// `keep` is false when a newer frame is already due, so nobody will see this one.
    fn decode(&mut self, frame: &[u8], keep: Option<&mut Picture>) -> Result<bool, String>;
}

struct H264 {
    decoder: openh264::decoder::Decoder,
    colours: ColourSpace,
}

impl Decoder for H264 {
    fn decode(&mut self, frame: &[u8], keep: Option<&mut Picture>) -> Result<bool, String> {
        // Only look through frames that start with more than a picture.
        if frame.get(4).is_some_and(|b| matches!(b & 31, 6..=9))
            && let Some((sps, _)) = mp4::parameter_sets(frame)
            && let Some((_, _, colours)) = mp4::picture_info(&sps)
        {
            self.colours = colours;
        }
        let Some(yuv) = self.decoder.decode(frame).map_err(|e| e.to_string())? else { return Ok(false) };
        if let Some(out) = keep {
            let ((w, h), (sy, su, sv)) = (yuv.dimensions(), yuv.strides());
            out.copy_from(&PictureRef {
                width: w as u32,
                height: h as u32,
                planes: [yuv.y(), yuv.u(), yuv.v()],
                strides: [sy, su, sv],
            });
            out.convert_from(self.colours);
        }
        Ok(true)
    }
}

struct Vp8(vp8_decoder::Decoder);

impl Decoder for Vp8 {
    fn decode(&mut self, frame: &[u8], keep: Option<&mut Picture>) -> Result<bool, String> {
        // Frames come from strangers and this decoder is young: a panic must only cost a frame.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let Some(p) = self.0.decode(frame).map_err(|e| e.to_string())? else { return Ok(false) };
            if let Some(out) = keep {
                out.copy_from(&PictureRef {
                    width: p.width,
                    height: p.height,
                    planes: [p.y, p.u, p.v],
                    strides: [p.y_stride, p.uv_stride, p.uv_stride],
                });
            }
            Ok(true)
        }));
        result.unwrap_or_else(|_| {
            self.0 = vp8_decoder::Decoder::new();
            Err("the VP8 decoder panicked".into())
        })
    }
}

fn decoder_for(codec: Codec) -> Result<Box<dyn Decoder>, String> {
    Ok(match codec {
        Codec::H264 => Box::new(H264 {
            decoder: openh264::decoder::Decoder::with_api_config(openh264()?, DecoderConfig::new())
                .map_err(|e| e.to_string())?,
            colours: BT601,
        }),
        Codec::Vp8 => Box::new(Vp8(vp8_decoder::Decoder::new())),
        Codec::Opus => return Err("not a video codec".into()),
    })
}

/// A complete encoded frame. H.264 has start codes in front of each unit.
pub struct EncodedFrame {
    pub captured: Instant,
    #[cfg_attr(not(test), allow(dead_code))]
    pub timestamp: u32,
    pub key: bool,
    pub data: Vec<u8>,
}

/// Puts packets in order and joins them into frames.
///
/// Packets wait until their moment comes, which is also how long lost ones have to be sent again.
#[derive(Default)]
pub struct Reassembler {
    /// By run and sequence number. A new run starts when the server switches simulcast layers.
    queue: BTreeMap<(u32, u64), TapPacket>,
    run: u32,
    layer: Option<u8>,
    next: Option<(u32, u64)>,
    codec: Option<Codec>,
    data: Vec<u8>,
    started: Option<(Instant, u32)>,
    key: bool,
    /// Part of the frame is missing.
    broken: bool,
    /// Nothing can be decoded until the next keyframe.
    wait_for_key: bool,
}

impl Reassembler {
    pub fn push(&mut self, p: TapPacket) {
        if self.layer != Some(p.layer) || self.codec != Some(p.codec) {
            self.layer = Some(p.layer);
            self.codec = Some(p.codec);
            self.run += 1;
        }
        self.queue.insert((self.run, p.seq), p);
    }

    pub fn clear(&mut self) {
        *self = Self { run: self.run + 1, wait_for_key: true, ..Self::default() };
    }

    /// Something went wrong further down: skip to the next keyframe.
    pub fn resync(&mut self) {
        self.wait_for_key = true;
    }

    /// True while a keyframe is needed to continue.
    pub fn stuck(&self) -> bool {
        self.wait_for_key
    }

    /// The next complete frame captured no later than `until`.
    pub fn pop(&mut self, until: Instant) -> Option<EncodedFrame> {
        while let Some(entry) = self.queue.first_entry() {
            if entry.get().captured > until {
                return None;
            }
            let ((run, seq), p) = entry.remove_entry();
            match self.next {
                Some((r, n)) if r == run => {
                    if seq < n {
                        continue; // came too late, its frame is gone
                    }
                    self.broken |= seq > n;
                }
                // A new layer begins with a keyframe.
                _ => self.restart(),
            }
            self.next = Some((run, seq + 1));
            if self.started.is_some_and(|(_, ts)| ts != p.timestamp) {
                // The last packet of the previous frame, which has the marker, got lost.
                self.restart();
                self.wait_for_key = true;
            }
            self.started.get_or_insert((p.captured, p.timestamp));
            let ok = match p.codec {
                Codec::H264 => h264_append(&p.payload, &mut self.data, &mut self.key),
                Codec::Vp8 => vp8_append(&p.payload, &mut self.data, &mut self.key),
                Codec::Opus => false,
            };
            self.broken |= !ok;
            if !p.marker {
                continue;
            }
            let (captured, timestamp) = self.started.take().expect("set above");
            let frame =
                EncodedFrame { captured, timestamp, key: self.key, data: std::mem::take(&mut self.data) };
            let broken = self.broken;
            self.restart();
            if broken {
                self.wait_for_key = true;
            } else if frame.data.is_empty() {
                // Only padding.
            } else if frame.key || !self.wait_for_key {
                self.wait_for_key = false;
                return Some(frame);
            }
        }
        None
    }

    fn restart(&mut self) {
        self.data.clear();
        self.started = None;
        self.key = false;
        self.broken = false;
    }
}

/// One camera or screen being decoded.
#[derive(Default)]
pub struct VideoTrack {
    packets: Reassembler,
    decoder: Option<(Codec, Box<dyn Decoder>)>,
    picture: Picture,
    /// `picture` holds something.
    ready: bool,
    /// A keyframe has arrived, so there is or will be a picture.
    promising: bool,
}

pub struct Progress {
    pub new_picture: bool,
    pub need_keyframe: bool,
}

impl VideoTrack {
    pub fn push(&mut self, p: TapPacket) {
        self.promising |= is_keyframe_start(p.codec, &p.payload);
        self.packets.push(p);
    }

    pub fn is_promising(&self) -> bool {
        self.promising
    }

    /// Whether its frames can go into an MP4 as they are.
    pub fn is_h264(&self) -> bool {
        self.packets.codec == Some(Codec::H264)
    }

    /// The next frame without decoding it.
    pub fn take_encoded(&mut self, until: Instant) -> Option<EncodedFrame> {
        self.packets.pop(until)
    }

    pub fn needs_keyframe(&self) -> bool {
        self.packets.stuck()
    }

    pub fn picture(&self) -> Option<&Picture> {
        self.ready.then_some(&self.picture)
    }

    /// Forget everything, for example because the camera was turned off.
    pub fn clear(&mut self) {
        self.packets.clear();
        self.decoder = None;
        self.ready = false;
        self.promising = false;
        self.picture = Picture::default();
    }

    /// Decode everything captured up to `until`.
    pub fn advance(&mut self, until: Instant) -> Progress {
        let mut new_picture = false;
        let mut frame = self.packets.pop(until);
        while let Some(f) = frame {
            frame = self.packets.pop(until);
            let keep = frame.is_none().then_some(&mut self.picture);
            let kept = keep.is_some();
            match decode(&mut self.decoder, self.packets.codec, &f, keep) {
                Ok(shown) => new_picture |= shown && kept,
                Err(e) => {
                    tracing::debug!("skipping to the next keyframe: {e}");
                    self.decoder = None;
                    self.packets.resync();
                    if frame.as_ref().is_some_and(|f| !f.key) {
                        frame = self.packets.pop(until);
                    }
                }
            }
        }
        self.ready |= new_picture;
        Progress { new_picture, need_keyframe: self.packets.stuck() }
    }
}

fn decode(
    decoder: &mut Option<(Codec, Box<dyn Decoder>)>,
    codec: Option<Codec>,
    f: &EncodedFrame,
    keep: Option<&mut Picture>,
) -> Result<bool, String> {
    let codec = codec.ok_or("no codec")?;
    if decoder.as_ref().is_none_or(|(c, _)| *c != codec) {
        *decoder = Some((codec, decoder_for(codec)?));
    }
    decoder.as_mut().expect("just set").1.decode(&f.data, keep)
}

const START: [u8; 4] = [0, 0, 0, 1];

/// RFC 6184: single units, STAP-A and FU-A. False if the packet makes no sense.
fn h264_append(payload: &[u8], out: &mut Vec<u8>, key: &mut bool) -> bool {
    let Some(&first) = payload.first() else { return true };
    let mut unit = |nal: &[u8]| {
        if let Some(b) = nal.first() {
            *key |= b & 31 == 5;
            out.extend(START);
            out.extend(nal);
        }
    };
    match first & 31 {
        1..=23 => unit(payload),
        24 => {
            let mut rest = &payload[1..];
            while let [a, b, tail @ ..] = rest {
                let len = u16::from_be_bytes([*a, *b]) as usize;
                let Some(nal) = tail.get(..len) else { return false };
                unit(nal);
                rest = &tail[len..];
            }
        }
        28 => {
            let [_, header, body @ ..] = payload else { return false };
            if header & 0x80 != 0 {
                *key |= header & 31 == 5;
                out.extend(START);
                out.push(first & 0xe0 | header & 31);
            } else if out.is_empty() {
                return false;
            }
            out.extend(body);
        }
        _ => return false,
    }
    true
}

/// RFC 7741: strip the descriptor.
fn vp8_append(payload: &[u8], out: &mut Vec<u8>, key: &mut bool) -> bool {
    let Some(&first) = payload.first() else { return true };
    let mut at = 1;
    if first & 0x80 != 0 {
        let Some(&x) = payload.get(1) else { return false };
        at = 2;
        if x & 0x80 != 0 {
            let Some(&id) = payload.get(at) else { return false };
            at += if id & 0x80 != 0 { 2 } else { 1 };
        }
        at += (x & 0x40 != 0) as usize + (x & 0x30 != 0) as usize;
    }
    let Some(body) = payload.get(at..) else { return false };
    if first & 0x17 == 0x10 {
        out.clear();
        *key = body.first().is_some_and(|b| b & 1 == 0);
    } else if out.is_empty() {
        return false;
    }
    out.extend(body);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn packet(seq: u64, ts: u32, marker: bool, payload: &[u8], at: Instant) -> TapPacket {
        TapPacket {
            track: 1,
            codec: Codec::H264,
            layer: 0,
            seq,
            timestamp: ts,
            marker,
            payload: payload.into(),
            captured: at,
        }
    }

    const KEY: &[u8] = &[0x65, 1, 2];
    const DELTA: &[u8] = &[0x41, 3, 4];

    fn pop_all(r: &mut Reassembler, until: Instant) -> Vec<(u32, bool)> {
        std::iter::from_fn(|| r.pop(until)).map(|f| (f.timestamp, f.key)).collect()
    }

    #[test]
    fn packets_are_put_in_order_and_wait_for_their_time() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut r = Reassembler::default();
        r.push(packet(10, 0, true, KEY, t0));
        r.push(packet(12, 60, true, DELTA, at(66)));
        r.push(packet(11, 30, true, DELTA, at(33)));
        assert_eq!(pop_all(&mut r, at(40)), [(0, true), (30, false)]);
        assert_eq!(pop_all(&mut r, at(70)), [(60, false)]);
        assert!(!r.stuck());
    }

    #[test]
    fn a_lost_packet_skips_to_the_next_keyframe() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        for (seq, ts, payload) in [(1, 0, KEY), (3, 60, DELTA), (4, 90, DELTA)] {
            r.push(packet(seq, ts, true, payload, t));
        }
        assert_eq!(pop_all(&mut r, t), [(0, true)]);
        assert!(r.stuck());
        r.push(packet(5, 120, true, KEY, t));
        r.push(packet(6, 150, true, DELTA, t));
        assert_eq!(pop_all(&mut r, t), [(120, true), (150, false)]);
        // Far too late to be of use.
        r.push(packet(2, 30, true, DELTA, t));
        assert_eq!(pop_all(&mut r, t), []);
        assert!(!r.stuck());
    }

    #[test]
    fn a_new_layer_has_its_own_numbering() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        r.push(packet(900, 0, true, KEY, t));
        let mut p = packet(5, 30, true, KEY, t);
        p.layer = 2;
        r.push(p);
        assert_eq!(pop_all(&mut r, t), [(0, true), (30, true)]);
        assert!(!r.stuck());
    }

    #[test]
    fn h264_packet_types() {
        let (mut out, mut key) = (vec![], false);
        assert!(h264_append(&[24, 0, 2, 0x67, 9, 0, 1, 0x68], &mut out, &mut key));
        assert!(!key);
        assert!(h264_append(&[0x7c, 0x85, 1, 2], &mut out, &mut key));
        assert!(h264_append(&[0x7c, 0x45, 3], &mut out, &mut key));
        assert!(key);
        assert_eq!(out, [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 1, 2, 3]);
        // Broken lengths and orphaned fragments are noticed.
        assert!(!h264_append(&[24, 0, 9, 1], &mut out, &mut key));
        assert!(!h264_append(&[0x7c, 0x05, 1], &mut vec![], &mut key));
    }

    #[test]
    fn vp8_descriptors_are_removed() {
        let (mut out, mut key) = (vec![], false);
        // 15-bit picture id, TL0PICIDX and temporal layer.
        assert!(vp8_append(&[0x90, 0xe0, 0x81, 0x23, 7, 0x20, 0x00, 5], &mut out, &mut key));
        assert_eq!((out.as_slice(), key), (&[0x00, 5][..], true));
        assert!(vp8_append(&[0x00, 6], &mut out, &mut key));
        assert_eq!(out, [0, 5, 6]);
        assert!(!vp8_append(&[0x90, 0x80], &mut vec![], &mut key));
    }
}
