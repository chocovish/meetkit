//! Rewrites RTP so that switching between simulcast layers or between speakers looks like one
//! continuous stream to the receiver.

use std::time::Instant;

use str0m::rtp::{Vp8Descriptor, Vp8Patch};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Opus,
    H264,
    Vp8,
}

impl Codec {
    pub fn clock_rate(self) -> u32 {
        if self == Codec::Opus { 48_000 } else { 90_000 }
    }
}

/// True if this packet begins a frame a decoder can start from.
pub fn is_keyframe_start(codec: Codec, payload: &[u8]) -> bool {
    match codec {
        Codec::Opus => true,
        Codec::H264 => h264_starts_keyframe(payload),
        Codec::Vp8 => vp8_starts_keyframe(payload),
    }
}

/// Senders put the SPS in front of every IDR, and a decoder needs it, so wait for that.
fn h264_starts_keyframe(p: &[u8]) -> bool {
    const SPS: u8 = 7;
    let Some(&first) = p.first() else { return false };
    match first & 0x1f {
        SPS => true,
        // STAP-A: several NAL units, each after a 2-byte length.
        24 => {
            let mut rest = &p[1..];
            while rest.len() > 2 {
                let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                if rest[2] & 0x1f == SPS {
                    return true;
                }
                match rest.get(2 + len..) {
                    Some(r) => rest = r,
                    None => return false,
                }
            }
            false
        }
        // FU-A carrying the first fragment of an SPS. Unusual but legal.
        28 => p.get(1).is_some_and(|h| h & 0x80 != 0 && h & 0x1f == SPS),
        _ => false,
    }
}

fn vp8_starts_keyframe(p: &[u8]) -> bool {
    let Some(&d) = p.first() else { return false };
    // Start of partition 0.
    if d & 0x10 == 0 || d & 0x07 != 0 {
        return false;
    }
    let Some(header) = vp8_payload_offset(p).and_then(|o| p.get(o)) else { return false };
    header & 0x01 == 0
}

/// Bytes of VP8 payload descriptor before the frame data.
pub fn vp8_payload_offset(p: &[u8]) -> Option<usize> {
    let first = *p.first()?;
    let mut i = 1;
    if first & 0x80 != 0 {
        let ext = *p.get(i)?;
        i += 1;
        if ext & 0x80 != 0 {
            i += if *p.get(i)? & 0x80 != 0 { 2 } else { 1 };
        }
        if ext & 0x40 != 0 {
            i += 1;
        }
        if ext & 0x30 != 0 {
            i += 1;
        }
    }
    (i < p.len()).then_some(i)
}

/// Finds the packets at which someone can start to receive a stream.
#[derive(Debug, Default)]
pub struct Entrance {
    newest: Option<u64>,
}

impl Entrance {
    /// Call for every packet of the stream.
    pub fn opens(&mut self, codec: Codec, seq: u64, payload: &[u8]) -> bool {
        // When a keyframe's first packet was lost and comes late, the packets after it are already gone.
        // Starting there would leave a hole that can't be filled. The next keyframe will do.
        let late = self.newest.is_some_and(|n| seq <= n);
        if !late {
            self.newest = Some(seq);
        }
        !late && is_keyframe_start(codec, payload)
    }
}

/// Maps one or more source streams onto a single outgoing one.
#[derive(Debug)]
pub struct Munger {
    clock_rate: u32,
    started: bool,
    /// Outgoing minus incoming.
    seq_offset: i64,
    ts_offset: u32,
    /// First source sequence number since the last switch. Older ones belong to the past.
    source_start: u64,
    last_seq: u64,
    last_ts: u32,
    last_wallclock: Option<Instant>,
    vp8: Vp8State,
}

#[derive(Debug, Default)]
struct Vp8State {
    pic_offset: u16,
    tl0_offset: u8,
    last_pic: Option<u16>,
    last_tl0: Option<u8>,
}

pub struct Mapped {
    pub seq: u64,
    pub ts: u32,
    pub vp8_patch: Option<Vp8Patch>,
}

impl Munger {
    /// `first_seq` must be below 65536, since receivers start with a rollover count of zero.
    pub fn new(clock_rate: u32, first_seq: u16) -> Self {
        Self {
            clock_rate,
            started: false,
            seq_offset: 0,
            ts_offset: 0,
            source_start: 0,
            last_seq: first_seq as u64,
            last_ts: 0,
            last_wallclock: None,
            vp8: Vp8State::default(),
        }
    }

    /// Continue the outgoing stream from a new source, whose next packet is `(seq, ts)`.
    pub fn switch(&mut self, codec: Codec, seq: u64, ts: u32, wallclock: Instant, payload: &[u8]) {
        self.seq_offset = (self.last_seq + 1) as i64 - seq as i64;
        self.source_start = seq;
        let next_ts = match self.last_wallclock {
            // Advance by the real time that passed, and never go backwards.
            Some(last) => {
                let elapsed = wallclock.saturating_duration_since(last).as_secs_f64();
                let ticks = (elapsed * self.clock_rate as f64).min(u32::MAX as f64 / 4.0) as u32;
                self.last_ts.wrapping_add(ticks.max(1))
            }
            None => ts,
        };
        self.ts_offset = next_ts.wrapping_sub(ts);
        self.started = true;

        if codec == Codec::Vp8
            && let Ok(d) = Vp8Descriptor::parse(payload)
        {
            if let (Some(last), Some(pic)) = (self.vp8.last_pic, d.picture_id()) {
                self.vp8.pic_offset = last.wrapping_add(1).wrapping_sub(pic);
            }
            if let (Some(last), Some(tl0)) = (self.vp8.last_tl0, d.tl0_pic_idx()) {
                self.vp8.tl0_offset = last.wrapping_add(1).wrapping_sub(tl0);
            }
        }
    }

    pub fn map(
        &mut self,
        codec: Codec,
        seq: u64,
        ts: u32,
        wallclock: Instant,
        payload: &[u8],
    ) -> Option<Mapped> {
        if !self.started || seq < self.source_start {
            return None;
        }
        let out_seq = u64::try_from(seq as i64 + self.seq_offset).ok()?;
        let out_ts = ts.wrapping_add(self.ts_offset);
        let newest = out_seq > self.last_seq;
        if newest {
            self.last_seq = out_seq;
            self.last_ts = out_ts;
            self.last_wallclock = Some(wallclock);
        }

        let vp8_patch = if codec == Codec::Vp8 { self.patch_vp8(payload, newest) } else { None };
        Some(Mapped { seq: out_seq, ts: out_ts, vp8_patch })
    }

    fn patch_vp8(&mut self, payload: &[u8], newest: bool) -> Option<Vp8Patch> {
        let d = Vp8Descriptor::parse(payload).ok()?;
        let mut patch = d.patch();
        let mut changed = false;
        if let Some(pic) = d.picture_id() {
            // Chrome always sends the 15-bit form.
            let out = pic.wrapping_add(self.vp8.pic_offset) & 0x7fff;
            if newest {
                self.vp8.last_pic = Some(out);
            }
            if self.vp8.pic_offset != 0 {
                patch = patch.picture_id(out);
                changed = true;
            }
        }
        if let Some(tl0) = d.tl0_pic_idx() {
            let out = tl0.wrapping_add(self.vp8.tl0_offset);
            if newest {
                self.vp8.last_tl0 = Some(out);
            }
            if self.vp8.tl0_offset != 0 {
                patch = patch.tl0_pic_idx(out);
                changed = true;
            }
        }
        if changed { patch.build().ok() } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn detects_h264_keyframes() {
        let sps_pps = [24u8, 0, 2, 0x67, 1, 0, 2, 0x68, 1];
        assert!(is_keyframe_start(Codec::H264, &sps_pps));
        assert!(is_keyframe_start(Codec::H264, &[0x67, 1, 2]));
        assert!(!is_keyframe_start(Codec::H264, &[0x41, 1, 2]), "P slice");
        assert!(!is_keyframe_start(Codec::H264, &[0x7c, 0x85, 0]), "IDR without SPS");
        assert!(!is_keyframe_start(Codec::H264, &[]));
        // A truncated STAP-A must not panic.
        assert!(!is_keyframe_start(Codec::H264, &[24, 0xff, 0xff, 0x41]));
    }

    #[test]
    fn a_keyframe_whose_start_comes_late_is_not_an_entrance() {
        let (key, delta) = ([0x67, 1, 2], [0x41, 1, 2]);
        let mut e = Entrance::default();
        assert!(e.opens(Codec::H264, 10, &key));
        assert!(!e.opens(Codec::H264, 11, &delta));
        // 12 starts a keyframe, but got lost and is sent again after 13.
        assert!(!e.opens(Codec::H264, 13, &delta));
        assert!(!e.opens(Codec::H264, 12, &key));
        assert!(e.opens(Codec::H264, 14, &key));
    }

    #[test]
    fn detects_vp8_keyframes() {
        assert!(is_keyframe_start(Codec::Vp8, &[0x10, 0x00, 0, 0]));
        assert!(!is_keyframe_start(Codec::Vp8, &[0x10, 0x01, 0, 0]), "inter frame");
        assert!(!is_keyframe_start(Codec::Vp8, &[0x00, 0x00, 0, 0]), "continuation");
        // Extended descriptor with 15-bit picture id, TL0PICIDX and TID.
        assert!(is_keyframe_start(Codec::Vp8, &[0x90, 0xe0, 0x80, 1, 5, 0, 0x00, 0]));
        assert!(!is_keyframe_start(Codec::Vp8, &[0x90, 0xe0, 0x80]));
    }

    #[test]
    fn switching_sources_keeps_the_stream_continuous() {
        let t0 = Instant::now();
        let mut m = Munger::new(90_000, 100);
        m.switch(Codec::H264, 5_000, 1_000_000, t0, &[]);
        let a = m.map(Codec::H264, 5_000, 1_000_000, t0, &[]).unwrap();
        let b = m.map(Codec::H264, 5_001, 1_003_000, t0 + Duration::from_millis(33), &[]).unwrap();
        assert_eq!((a.seq, b.seq), (101, 102));
        assert_eq!(b.ts.wrapping_sub(a.ts), 3_000);

        // Another layer, with unrelated numbering, 33 ms later.
        let t2 = t0 + Duration::from_millis(66);
        m.switch(Codec::H264, 70_000, 42, t2, &[]);
        let c = m.map(Codec::H264, 70_000, 42, t2, &[]).unwrap();
        assert_eq!(c.seq, 103);
        assert!((2_900..3_100).contains(&c.ts.wrapping_sub(b.ts)));
        // Late packets from before the switch point are dropped.
        assert!(m.map(Codec::H264, 69_999, 0, t2, &[]).is_none());
    }

    #[test]
    fn upstream_loss_leaves_a_gap_that_a_retransmission_can_fill() {
        let t = Instant::now();
        let mut m = Munger::new(90_000, 1);
        m.switch(Codec::H264, 10, 0, t, &[]);
        assert_eq!(m.map(Codec::H264, 10, 0, t, &[]).unwrap().seq, 2);
        assert_eq!(m.map(Codec::H264, 12, 0, t, &[]).unwrap().seq, 4);
        assert_eq!(m.map(Codec::H264, 11, 0, t, &[]).unwrap().seq, 3);
    }

    #[test]
    fn vp8_picture_ids_continue_across_a_switch() {
        let packet =
            |pic: u16, tl0: u8| vec![0x90, 0xe0, 0x80 | (pic >> 8) as u8, pic as u8, tl0, 0, 0x00, 0];
        let t = Instant::now();
        let mut m = Munger::new(90_000, 1);
        let first = packet(300, 9);
        m.switch(Codec::Vp8, 1, 0, t, &first);
        assert!(m.map(Codec::Vp8, 1, 0, t, &first).unwrap().vp8_patch.is_none());
        let other = packet(17, 200);
        m.switch(Codec::Vp8, 900, 0, t, &other);
        assert!(m.map(Codec::Vp8, 900, 0, t, &other).unwrap().vp8_patch.is_some());
        assert_eq!(m.vp8.last_pic, Some(301));
        assert_eq!(m.vp8.last_tl0, Some(10));
    }
}
