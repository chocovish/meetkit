//! Works out who is talking from the audio levels browsers attach to each packet.

use std::time::{Duration, Instant};

/// Level below which someone counts as silent, in dB below full scale.
const SPEAKING_DB: f32 = -50.0;
/// How long someone keeps counting as speaking after their last voiced packet.
const HOLD: Duration = Duration::from_millis(600);
/// Head start for people already being forwarded, so slots don't flip on small differences.
const INCUMBENT_BONUS_DB: f32 = 4.0;

#[derive(Debug, Clone, Default)]
pub struct Loudness {
    /// Smoothed level in dB, from -127 to 0.
    db: f32,
    last_voice: Option<Instant>,
    last_packet: Option<Instant>,
}

impl Loudness {
    pub fn new() -> Self {
        Self { db: -127.0, last_voice: None, last_packet: None }
    }

    pub fn update(&mut self, level_db: i8, voice: Option<bool>, now: Instant) {
        let level = level_db as f32;
        // Rise quickly, fall slowly.
        let k = if level > self.db { 0.3 } else { 0.05 };
        self.db += (level - self.db) * k;
        self.last_packet = Some(now);
        if level > SPEAKING_DB && voice != Some(false) && self.db > SPEAKING_DB {
            self.last_voice = Some(now);
        }
    }

    /// Fades out when packets stop, as they do with silence suppression.
    pub fn tick(&mut self, now: Instant) {
        if self.last_packet.is_some_and(|t| now.duration_since(t) > Duration::from_millis(200)) {
            self.db += (-127.0 - self.db) * 0.2;
        }
    }

    pub fn silence(&mut self) {
        *self = Self::new();
    }

    pub fn is_speaking(&self, now: Instant) -> bool {
        self.last_voice.is_some_and(|t| now.duration_since(t) < HOLD)
    }

    /// 0 to 1, for level meters.
    pub fn normalised(&self) -> f32 {
        ((self.db - SPEAKING_DB) / -SPEAKING_DB).clamp(0.0, 1.0)
    }

    fn score(&self, now: Instant) -> f32 {
        self.db + if self.is_speaking(now) { 30.0 } else { 0.0 }
    }
}

/// The `n` loudest, preferring those in `current`.
pub fn loudest<K: Copy + PartialEq + Ord>(
    levels: impl Iterator<Item = (K, Loudness)>,
    current: &[K],
    n: usize,
    now: Instant,
) -> Vec<K> {
    let mut scored: Vec<(K, f32)> = levels
        .map(|(k, l)| {
            let bonus = if current.contains(&k) { INCUMBENT_BONUS_DB } else { 0.0 };
            (k, l.score(now) + bonus)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(n);
    scored.into_iter().map(|(k, _)| k).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(l: &mut Loudness, db: i8, from: Instant, ms: u64) -> Instant {
        let mut t = from;
        for i in 0..ms / 20 {
            t = from + Duration::from_millis(i * 20);
            l.update(db, Some(db > -50), t);
        }
        t
    }

    #[test]
    fn talking_and_going_quiet() {
        let t0 = Instant::now();
        let mut l = Loudness::new();
        let t = talk(&mut l, -20, t0, 400);
        assert!(l.is_speaking(t));
        assert!(l.normalised() > 0.4);
        let t = talk(&mut l, -90, t, 1_000);
        assert!(!l.is_speaking(t));
    }

    #[test]
    fn a_single_loud_packet_is_not_speech() {
        let t0 = Instant::now();
        let mut l = Loudness::new();
        l.update(-10, Some(true), t0);
        assert!(!l.is_speaking(t0));
    }

    #[test]
    fn loudest_prefers_incumbents_on_near_ties() {
        let t0 = Instant::now();
        let (mut a, mut b, mut c) = (Loudness::new(), Loudness::new(), Loudness::new());
        talk(&mut a, -30, t0, 1_000);
        let t = talk(&mut b, -28, t0, 1_000);
        talk(&mut c, -90, t0, 1_000);
        let all = || [(1, a.clone()), (2, b.clone()), (3, c.clone())].into_iter();
        assert_eq!(loudest(all(), &[], 1, t), [2]);
        assert_eq!(loudest(all(), &[1], 1, t), [1]);
        assert_eq!(loudest(all(), &[3], 2, t), [2, 1]);
    }
}
