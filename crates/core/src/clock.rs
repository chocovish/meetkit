//! Converts a sender's RTP timestamps to local time.
//!
//! Audio and video use unrelated RTP clocks. Sender reports tie both to the sender's own clock,
//! which this maps to ours, so lips and voice line up in recordings and for viewers.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The sender's clock against ours. Shared by all tracks of one connection.
#[derive(Debug, Default)]
pub struct SenderClock {
    /// Local time (µs since `epoch`) minus sender time (µs since 1970). The smallest seen is the
    /// one with the least network delay.
    offset_us: Option<i64>,
}

/// One track's RTP clock.
#[derive(Debug, Default)]
pub struct TrackClock {
    report: Option<(i64, u32)>,
    /// Fallback until the first report: earliest arrival for a given timestamp.
    arrival: Option<(i64, u32)>,
}

fn system_us(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0)
}

/// Signed distance from `b` to `a` across the 32-bit wrap.
fn ts_diff(a: u32, b: u32) -> i64 {
    a.wrapping_sub(b) as i32 as i64
}

impl SenderClock {
    pub fn on_report(&mut self, epoch: Instant, ntp: SystemTime, received: Instant) {
        let local = received.saturating_duration_since(epoch).as_micros() as i64;
        let sample = local - system_us(ntp);
        self.offset_us = Some(match self.offset_us {
            // A jump of over a second means the sender's clock was changed.
            Some(old) if (sample - old).abs() > 1_000_000 => sample,
            // Creep up slowly so a drifting clock is followed.
            Some(old) => sample.min(old + 50),
            None => sample,
        });
    }
}

impl TrackClock {
    pub fn on_report(&mut self, ntp: SystemTime, rtp: u32) {
        self.report = Some((system_us(ntp), rtp));
    }

    pub fn wallclock(
        &mut self,
        sender: &SenderClock,
        epoch: Instant,
        rtp: u32,
        rate: u32,
        arrived: Instant,
    ) -> Instant {
        let to_us = |ticks: i64| ticks * 1_000_000 / rate as i64;
        let arrived_us = arrived.saturating_duration_since(epoch).as_micros() as i64;

        let us = if let (Some((ntp, base)), Some(offset)) = (self.report, sender.offset_us) {
            ntp + offset + to_us(ts_diff(rtp, base))
        } else {
            let (base_us, base) = *self.arrival.get_or_insert((arrived_us, rtp));
            let expected = base_us + to_us(ts_diff(rtp, base));
            if arrived_us < expected {
                self.arrival = Some((arrived_us, rtp));
                arrived_us
            } else {
                expected
            }
        };
        // Distrust a sender whose clock makes no sense.
        let us = if (us - arrived_us).abs() > 5_000_000 { arrived_us } else { us };
        epoch + Duration::from_micros(us.max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_and_video_captured_together_map_to_the_same_time() {
        let epoch = Instant::now();
        let at = |ms: u64| epoch + Duration::from_millis(ms);
        // A sender whose clock is an hour ahead.
        let sender_time = |ms: u64| UNIX_EPOCH + Duration::from_millis(3_600_000 + ms);
        let mut clock = SenderClock::default();
        let (mut audio, mut video) = (TrackClock::default(), TrackClock::default());
        clock.on_report(epoch, sender_time(1_000), at(1_040));
        audio.on_report(sender_time(1_000), 48_000);
        clock.on_report(epoch, sender_time(1_100), at(1_120));
        video.on_report(sender_time(1_100), 9_000);

        let a = audio.wallclock(&clock, epoch, 48_000 * 2, 48_000, at(2_050));
        let v = video.wallclock(&clock, epoch, 9_000 + 81_000, 90_000, at(2_090));
        assert_eq!(a, v);
        assert_eq!(a, at(2_020));
    }

    #[test]
    fn falls_back_to_arrival_times_and_survives_wrap() {
        let epoch = Instant::now();
        let at = |ms: u64| epoch + Duration::from_millis(ms);
        let clock = SenderClock::default();
        let mut t = TrackClock::default();
        let start = u32::MAX - 100;
        assert_eq!(t.wallclock(&clock, epoch, start, 48_000, at(500)), at(500));
        // 20 ms later by timestamp, but 60 ms late in arriving.
        assert_eq!(t.wallclock(&clock, epoch, start.wrapping_add(960), 48_000, at(580)), at(520));
    }

    #[test]
    fn nonsense_reports_are_ignored() {
        let epoch = Instant::now();
        let mut clock = SenderClock::default();
        let mut t = TrackClock::default();
        clock.on_report(epoch, UNIX_EPOCH + Duration::from_secs(10), epoch);
        t.on_report(UNIX_EPOCH + Duration::from_secs(9_999), 0);
        let now = epoch + Duration::from_secs(1);
        assert_eq!(t.wallclock(&clock, epoch, 0, 90_000, now), now);
    }
}
