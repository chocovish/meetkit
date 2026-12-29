//! Decodes everyone's Opus, mixes it, and encodes AAC.

use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

use fdk_aac::enc::{AudioObjectType, BitRate, ChannelMode, Encoder, EncoderParams, Transport};
use meetkit_core::tap::TapPacket;
use opusic_sys::{OpusDecoder, opus_decode_float, opus_decoder_create, opus_decoder_destroy};

pub const RATE: u32 = 48_000;
/// Samples per channel in one AAC frame.
pub const AAC_FRAME: usize = 1_024;
/// Opus frames are 120 ms at most.
const MAX_OPUS: usize = 5_760;
/// Follow a small timing error only in silence, and a larger one at once.
const DRIFT_QUIET: i64 = RATE as i64 / 200;
const DRIFT_MAX: i64 = RATE as i64 / 20;
/// Lost packets beyond this are left silent. Made-up sound gets worse quickly.
const MAX_CONCEALED: u64 = 5;

struct Opus(*mut OpusDecoder);

// The decoder is plain memory without ties to a thread.
unsafe impl Send for Opus {}

impl Opus {
    fn new() -> Result<Self, String> {
        let mut err = 0;
        // Safe: returns null on failure, which is checked.
        let p = unsafe { opus_decoder_create(RATE as i32, 2, &mut err) };
        if p.is_null() { Err(format!("Opus error {err}")) } else { Ok(Self(p)) }
    }

    /// Decode a packet, or make up `samples` when it is `None`. Returns samples per channel.
    fn decode(&mut self, data: Option<&[u8]>, fec: bool, samples: usize, out: &mut [f32]) -> usize {
        let room = samples.min(out.len() / 2) as i32;
        let (ptr, len) = data.map_or((std::ptr::null(), 0), |d| (d.as_ptr(), d.len() as i32));
        // Safe: `ptr` is valid for `len` bytes and `out` for `room` stereo samples.
        let n = unsafe { opus_decode_float(self.0, ptr, len, out.as_mut_ptr(), room, fec as i32) };
        n.max(0) as usize
    }
}

impl Drop for Opus {
    fn drop(&mut self) {
        // Safe: created by `opus_decoder_create` and dropped once.
        unsafe { opus_decoder_destroy(self.0) }
    }
}

/// One microphone.
pub struct AudioTrack {
    queue: BTreeMap<u64, TapPacket>,
    decoder: Opus,
    next_seq: Option<u64>,
    /// Where the next sample goes, and the RTP timestamp it should have.
    position: Option<(i64, u32)>,
    pcm: Vec<f32>,
}

impl AudioTrack {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            queue: BTreeMap::new(),
            decoder: Opus::new()?,
            next_seq: None,
            position: None,
            pcm: vec![0.0; MAX_OPUS * 2],
        })
    }

    pub fn push(&mut self, p: TapPacket) {
        self.queue.insert(p.seq, p);
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        (self.next_seq, self.position) = (None, None);
    }

    /// Mix in everything that starts before `until`. `sample_at` maps capture times to samples.
    pub fn advance(&mut self, until: i64, sample_at: impl Fn(Instant) -> i64, mix: &mut Mixer) {
        while let Some(entry) = self.queue.first_entry() {
            let p = entry.get();
            let due = sample_at(p.captured);
            let lost = self.next_seq.map_or(0, |n| p.seq.saturating_sub(n));
            // In a run of packets each one starts where the last one ended. After a silence,
            // when nothing is sent, the timestamp says how much later this is.
            let (at, expected) = self.position.unwrap_or((due, p.timestamp));
            let skipped = p.timestamp.wrapping_sub(expected) as i32 as i64;
            let hole = (1..=MAX_CONCEALED).contains(&lost) && (1..=MAX_OPUS as i64).contains(&skipped);
            // A hole before this packet must be filled when the hole is due.
            if due - if hole { skipped } else { 0 } >= until {
                return;
            }
            let (seq, p) = entry.remove_entry();
            if self.next_seq.is_some_and(|n| seq < n) || p.payload.is_empty() {
                continue;
            }
            self.next_seq = Some(seq + 1);
            if hole {
                self.conceal(&p, skipped as usize, at, mix);
            }
            let mut at = at + skipped;
            let n = self.decoder.decode(Some(&p.payload), false, MAX_OPUS, &mut self.pcm);
            let pcm = &self.pcm[..n * 2];
            let off = due - at;
            let quiet = || pcm.iter().all(|s| s.abs() < 0.01);
            if off.abs() > DRIFT_MAX || (off.abs() > DRIFT_QUIET && quiet()) {
                at = due;
            }
            mix.add(at, pcm);
            self.position = Some((at + n as i64, p.timestamp.wrapping_add(n as u32)));
        }
    }

    /// Fill a hole of `missing` samples before packet `p`.
    fn conceal(&mut self, p: &TapPacket, missing: usize, at: i64, mix: &mut Mixer) {
        let mut done = 0;
        while done < missing {
            let left = missing - done;
            let n = left.min(960);
            // The next packet has a rough copy of the one before it.
            let fec = left <= 960;
            let data = fec.then_some(&*p.payload);
            let n = self.decoder.decode(data, fec, n, &mut self.pcm);
            if n == 0 {
                break;
            }
            mix.add(at + done as i64, &self.pcm[..n * 2]);
            done += n;
        }
    }
}

/// The sum of all voices around the current moment.
#[derive(Default)]
pub struct Mixer {
    /// Interleaved stereo, starting at sample `start`.
    samples: VecDeque<f32>,
    start: i64,
    gain: f32,
}

impl Mixer {
    pub fn new() -> Self {
        Self { gain: 1.0, ..Default::default() }
    }

    fn add(&mut self, at: i64, pcm: &[f32]) {
        // Too late for what was already written.
        let skip = ((self.start - at).max(0) as usize * 2).min(pcm.len());
        let from = (at - self.start).max(0) as usize * 2;
        let pcm = &pcm[skip..];
        if self.samples.len() < from + pcm.len() {
            self.samples.resize(from + pcm.len(), 0.0);
        }
        for (s, v) in self.samples.range_mut(from..from + pcm.len()).zip(pcm) {
            *s += v;
        }
    }

    /// Take the next AAC frame's worth, turned down where several voices together are too loud.
    pub fn take(&mut self, out: &mut [i16; AAC_FRAME * 2]) {
        self.samples.resize(self.samples.len().max(out.len()), 0.0);
        let peak = self.samples.range(..out.len()).fold(0f32, |m, s| m.max(s.abs()));
        let wanted = if peak > 0.95 { 0.95 / peak } else { 1.0 };
        // Down at once, back up over about half a second.
        let target = wanted.min(self.gain + 0.04);
        let ramp = 128.0;
        for (i, (o, s)) in out.iter_mut().zip(self.samples.drain(..AAC_FRAME * 2)).enumerate() {
            let t = ((i / 2) as f32 / ramp).min(1.0);
            let gain = self.gain + (target - self.gain) * t;
            *o = ((s * gain).clamp(-1.0, 1.0) * 32_767.0) as i16;
        }
        self.gain = target;
        self.start += AAC_FRAME as i64;
    }
}

pub struct AacEncoder {
    encoder: Encoder,
    /// Goes into the file header.
    pub config: Vec<u8>,
    /// Samples of silence the encoder adds in front.
    pub delay: u32,
    buffer: Vec<u8>,
}

impl AacEncoder {
    pub fn new(bitrate: u32) -> Result<Self, String> {
        let encoder = Encoder::new(EncoderParams {
            bit_rate: BitRate::Cbr(bitrate),
            sample_rate: RATE,
            transport: Transport::Raw,
            channels: ChannelMode::Stereo,
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .map_err(|e| format!("AAC encoder: {e}"))?;
        let info = encoder.info().map_err(|e| format!("AAC encoder: {e}"))?;
        let config = info.confBuf[..info.confSize as usize].to_vec();
        Ok(Self { encoder, config, delay: info.nDelay, buffer: vec![0; 8_192] })
    }

    /// Always one frame in; at the start sometimes nothing comes out.
    pub fn encode(&mut self, pcm: &[i16; AAC_FRAME * 2]) -> Result<Option<Vec<u8>>, String> {
        let mut rest = &pcm[..];
        let mut out = None;
        while !rest.is_empty() {
            let r = self.encoder.encode(rest, &mut self.buffer).map_err(|e| e.to_string())?;
            if r.output_size > 0 {
                out = Some(self.buffer[..r.output_size].to_vec());
            }
            if r.input_consumed == 0 {
                break;
            }
            rest = &rest[r.input_consumed..];
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meetkit_core::Codec;
    use opusic_sys::*;
    use std::time::Duration;

    /// 20 ms packets, encoded the way browsers do: mono, with DTX and copies against loss.
    fn encode(packets: usize, application: i32, sample: impl Fn(usize) -> f32) -> Vec<Vec<u8>> {
        let mut err = 0;
        let mut out = vec![];
        unsafe {
            let enc = opus_encoder_create(48_000, 1, application, &mut err);
            for (request, value) in [
                (OPUS_SET_BITRATE_REQUEST, 32_000),
                (OPUS_SET_DTX_REQUEST, 1),
                (OPUS_SET_INBAND_FEC_REQUEST, 1),
                (OPUS_SET_PACKET_LOSS_PERC_REQUEST, 10),
            ] {
                assert_eq!(opus_encoder_ctl(enc, request, value), OPUS_OK);
            }
            for p in 0..packets {
                let pcm: Vec<i16> = (0..960).map(|i| (sample(p * 960 + i) * 32_767.0) as i16).collect();
                let mut buf = vec![0u8; 1_500];
                let n = opus_encode(enc, pcm.as_ptr(), 960, buf.as_mut_ptr(), 1_500);
                buf.truncate(n as usize);
                out.push(buf);
            }
            opus_encoder_destroy(enc);
        }
        out
    }

    fn sine(i: usize) -> f32 {
        (i as f32 * 0.0576).sin() * 0.49
    }

    fn rms(s: &[i16]) -> f32 {
        (s.iter().map(|v| (*v as f32 / 32_768.0).powi(2)).sum::<f32>() / s.len() as f32).sqrt()
    }

    /// Plays a second of tone without the packets in `lost`. Returns the loudness of each AAC frame.
    fn play(lost: &[usize], late_by: i64) -> Vec<f32> {
        play_packets(&encode(50, OPUS_APPLICATION_AUDIO, sine), |i| !lost.contains(&i), late_by)
    }

    fn play_packets(packets: &[Vec<u8>], arrives: impl Fn(usize) -> bool, late_by: i64) -> Vec<f32> {
        let t0 = Instant::now();
        let at = |i: usize| t0 + Duration::from_millis(100 + i as u64 * 20);
        let mut track = AudioTrack::new().unwrap();
        for (i, payload) in packets.iter().enumerate().filter(|(i, _)| arrives(*i)) {
            track.push(TapPacket {
                track: 1,
                codec: Codec::Opus,
                layer: 0,
                seq: i as u64,
                timestamp: (i as u32).wrapping_mul(960).wrapping_sub(5_000),
                marker: false,
                payload: payload.as_slice().into(),
                captured: at(i),
            });
        }
        let mut mix = Mixer::new();
        let sample = |t: Instant| (t - t0).as_micros() as i64 * 48 / 1_000 + late_by;
        let mut out = [0i16; AAC_FRAME * 2];
        (1..=packets.len() as i64 * 960 / AAC_FRAME as i64 + 13)
            .map(|i| {
                track.advance(i * AAC_FRAME as i64, sample, &mut mix);
                mix.take(&mut out);
                rms(&out)
            })
            .collect()
    }

    #[test]
    fn sound_lands_where_it_was_captured() {
        let loud = play(&[], 0);
        // Starts at 100 ms (frame 4.7) and lasts one second (until frame 51.5).
        assert!(loud[..4].iter().all(|v| *v == 0.0), "{loud:?}");
        assert!(loud[6..51].iter().all(|v| (0.3..0.4).contains(v)), "{loud:?}");
        assert!(loud[52..].iter().all(|v| *v == 0.0), "{loud:?}");
    }

    #[test]
    fn short_losses_are_filled_and_long_ones_stay_in_place() {
        let loud = play(&[20, 21], 0);
        assert!(loud[6..51].iter().all(|v| (0.15..0.4).contains(v)), "{loud:?}");
        let gap: Vec<usize> = (10..30).collect();
        let loud = play(&gap, 0);
        assert!(loud[16..32].iter().all(|v| *v < 0.05), "{loud:?}");
        assert!(loud[36..51].iter().all(|v| *v > 0.3), "{loud:?}");
    }

    /// Pauses are where decoders make sound up. That must fade out, not crack.
    #[test]
    fn pauses_and_losses_in_speech_stay_quiet() {
        // A fifth of a second of sound at the start of each second.
        let speech = |i: usize| if i % 48_000 < 9_600 { sine(i) } else { 0.0 };
        let packets = encode(200, OPUS_APPLICATION_VOIP, speech);
        let dtx = |i: usize| packets[i].len() <= 2;
        assert!((0..200).filter(|i| dtx(*i)).count() > 50);
        // Senders leave out all but the first of a run of empty packets.
        let sent = |i: usize| !dtx(i) || i == 0 || !dtx(i - 1);
        for every in [usize::MAX, 7, 3] {
            let loud = play_packets(&packets, |i| sent(i) && i % every != every - 1, 0);
            assert!(loud.iter().all(|v| *v < 0.42), "{every}: {loud:.2?}");
            for second in 0..4 {
                // The sound is over after 300 ms. Leave the decoder 100 ms to fade.
                let quiet = 19 + second * 47..49 + second * 47;
                assert!(loud[quiet].iter().all(|v| *v < 0.02), "{every}, {second}: {loud:.2?}");
            }
        }
    }

    #[test]
    fn many_voices_never_clip() {
        let mut mix = Mixer::new();
        let voice: Vec<f32> = (0..48_000 * 2).map(|i| (i as f32 * 0.03).sin() * 0.8).collect();
        for _ in 0..5 {
            mix.add(0, &voice);
        }
        let mut out = [0i16; AAC_FRAME * 2];
        for i in 0..40 {
            mix.take(&mut out);
            let peak = out.iter().map(|v| v.unsigned_abs()).max().unwrap();
            // The very first ramp may touch the ceiling.
            assert!(i == 0 || peak <= 31_500, "{i}: {peak}");
            assert!(i == 0 || peak > 28_000, "{i}: {peak}");
        }
    }

    #[test]
    fn aac_frames_come_out_one_for_one() {
        let mut aac = AacEncoder::new(128_000).unwrap();
        assert_eq!(aac.config, [0x11, 0x90]); // AAC-LC, 48 kHz, stereo
        let pcm = [500i16; AAC_FRAME * 2];
        let frames = (0..100).filter(|_| aac.encode(&pcm).unwrap().is_some()).count();
        assert!(frames >= 98, "{frames}");
        assert!((1_024..=4_096).contains(&aac.delay), "{}", aac.delay);
    }
}
