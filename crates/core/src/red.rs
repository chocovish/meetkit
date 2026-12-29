//! Sound that survives packet loss: each packet also carries the one or two before it (RFC 2198).
//!
//! Browsers can't ask us for lost sound again, and there would be no time to wait for it on slow
//! connections. This costs bandwidth, so only viewers who are losing packets get it.

use std::collections::VecDeque;
use std::sync::Arc;

/// How many earlier packets to repeat for a viewer who loses this share of packets.
pub fn copies_for(loss: f32, now: u8) -> u8 {
    match loss {
        l if l > 0.06 => 2,
        l if l > 0.015 => now.max(1),
        // Don't switch back and forth around the limit.
        l if l > 0.005 => now.min(1),
        _ => 0,
    }
}

/// The latest packets of one microphone.
#[derive(Default)]
pub struct History {
    packets: VecDeque<(u64, u32, Arc<[u8]>)>,
    /// The newest packet with one and with two copies, made when first needed.
    ready: [Option<Arc<[u8]>>; 2],
}

impl History {
    /// Call for every packet before asking for copies.
    pub fn push(&mut self, seq: u64, timestamp: u32, payload: Arc<[u8]>) {
        self.ready = [None, None];
        self.packets.push_back((seq, timestamp, payload));
        // Resent packets come late, so look a little further back than two.
        if self.packets.len() > 6 {
            self.packets.pop_front();
        }
    }

    /// The payload of the newest packet, with up to `copies` earlier ones. `pt` is the payload
    /// type of what is inside.
    pub fn with_copies(&mut self, copies: u8, pt: u8) -> Option<Arc<[u8]>> {
        let slot = (copies as usize).checked_sub(1)?.min(1);
        if self.ready[slot].is_none() {
            self.ready[slot] = Some(self.build(slot as u64 + 1, pt)?);
        }
        self.ready[slot].clone()
    }

    fn build(&self, copies: u64, pt: u8) -> Option<Arc<[u8]>> {
        let (seq, timestamp, payload) = self.packets.back()?;
        let earlier: Vec<_> = (1..=copies)
            .rev()
            .filter_map(|n| {
                let (_, ts, data) = self.packets.iter().find(|p| p.0 + n == *seq)?;
                let offset = timestamp.wrapping_sub(*ts);
                // Limits of the format. After a silence the previous packet is of no use anyway.
                (offset < 1 << 14 && data.len() < 1 << 10).then_some((offset, data))
            })
            .collect();
        let size = earlier.iter().map(|(_, d)| 4 + d.len()).sum::<usize>() + 1 + payload.len();
        if size > 1_100 {
            return None;
        }
        let mut out = Vec::with_capacity(size);
        for (offset, data) in &earlier {
            let head = (0x80 | pt as u32) << 24 | offset << 10 | data.len() as u32;
            out.extend_from_slice(&head.to_be_bytes());
        }
        out.push(pt);
        earlier.iter().for_each(|(_, data)| out.extend_from_slice(data));
        out.extend_from_slice(payload);
        Some(out.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_come_oldest_first() {
        let mut h = History::default();
        assert!(h.with_copies(1, 111).is_none());
        for i in 0..4u32 {
            h.push(i as u64, i * 960, vec![i as u8; i as usize + 1].into());
        }
        assert!(h.with_copies(0, 111).is_none());
        let one = [&[0x80 | 111, 0x0f, 0, 3, 111][..], &[2, 2, 2], &[3, 3, 3, 3]].concat();
        assert_eq!(h.with_copies(1, 111).unwrap()[..], one);
        let two = h.with_copies(2, 111).unwrap();
        assert_eq!(two[..9], [0x80 | 111, 0x1e, 0, 2, 0x80 | 111, 0x0f, 0, 3, 111]);
        assert_eq!(two[9..], [1, 1, 2, 2, 2, 3, 3, 3, 3]);
    }

    #[test]
    fn missing_and_distant_packets_are_left_out() {
        let mut h = History::default();
        h.push(5, 0, [1].into());
        h.push(7, 1_920, [2].into());
        assert_eq!(h.with_copies(1, 111).unwrap()[..], [111, 2]);
        h.push(6, 960, [3].into());
        assert_eq!(h.with_copies(1, 111).unwrap()[..], [0x80 | 111, 0x0f, 0, 1, 111, 1, 3]);
        h.push(8, 48_000, [4].into());
        assert_eq!(h.with_copies(2, 111).unwrap()[..], [111, 4]);
    }

    #[test]
    fn only_lossy_viewers_get_copies() {
        assert_eq!([0.0, 0.01, 0.03, 0.1].map(|l| copies_for(l, 0)), [0, 0, 1, 2]);
        assert_eq!([0.0, 0.01, 0.03, 0.1].map(|l| copies_for(l, 2)), [0, 1, 2, 2]);
    }
}
