//! Writes MP4.
//!
//! While recording, the file is a chain of self-contained fragments, so whatever was written
//! before a crash can be played. At the end an ordinary index is put in front, and one large
//! `mdat` box is declared around all fragments. To players the result is a normal, fast-starting
//! MP4, though only its first bytes were rewritten.
//!
//! ```text
//! recording:  ftyp  free(reserved)     | moov(empty) moof mdat moof mdat …
//! finished:   ftyp  moov(full)  free   mdat{ moov(empty) moof mdat moof mdat … }
//! ```

use crate::canvas::{BT601, ColourSpace};

pub const VIDEO_SCALE: u32 = 90_000;
/// Bytes kept free for the index. Enough for about four hours at 30 frames a second. Longer
/// recordings get their index at the end, which every player also accepts.
pub const RESERVED: usize = 4 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Format {
    H264 { width: u32, height: u32, colours: ColourSpace, sps: Vec<u8>, pps: Vec<u8> },
    Aac { rate: u32, config: Vec<u8>, delay: u32, bitrate: u32 },
}

impl Format {
    fn scale(&self) -> u32 {
        match self {
            Self::H264 { .. } => VIDEO_SCALE,
            Self::Aac { rate, .. } => *rate,
        }
    }
    fn is_video(&self) -> bool {
        matches!(self, Self::H264 { .. })
    }
}

struct Sample {
    size: u32,
    duration: u32,
    key: bool,
}

struct Chunk {
    /// From the first byte after the reserved space.
    offset: u64,
    samples: u32,
    /// Index into the track's formats.
    format: usize,
}

struct Track {
    /// More than one if the picture's size or encoder changes on the way.
    formats: Vec<Format>,
    current: usize,
    /// Written in the next fragment.
    pending: Vec<Sample>,
    pending_data: Vec<u8>,
    pending_start: u64,
    /// For the index.
    sizes: Vec<u32>,
    durations: Vec<(u32, u32)>,
    keys: Vec<u32>,
    chunks: Vec<Chunk>,
    duration: u64,
}

impl Track {
    fn new(format: Format) -> Self {
        Self {
            formats: vec![format],
            current: 0,
            pending: vec![],
            pending_data: vec![],
            pending_start: 0,
            sizes: vec![],
            durations: vec![],
            keys: vec![],
            chunks: vec![],
            duration: 0,
        }
    }

    fn scale(&self) -> u32 {
        self.formats[0].scale()
    }
    fn is_video(&self) -> bool {
        self.formats[0].is_video()
    }

    fn push(&mut self, data: &[u8], duration: u32, key: bool) {
        self.pending.push(Sample { size: data.len() as u32, duration, key });
        self.pending_data.extend_from_slice(data);
    }

    /// Move pending samples to the index. Their data was written at `offset`.
    fn commit(&mut self, offset: u64) {
        if self.pending.is_empty() {
            return;
        }
        let samples = self.pending.len() as u32;
        self.chunks.push(Chunk { offset, samples, format: self.current });
        let video = self.is_video();
        for s in self.pending.drain(..) {
            self.sizes.push(s.size);
            if s.key && video {
                self.keys.push(self.sizes.len() as u32);
            }
            match self.durations.last_mut() {
                Some((n, d)) if *d == s.duration => *n += 1,
                _ => self.durations.push((1, s.duration)),
            }
            self.duration += s.duration as u64;
        }
        self.pending_data.clear();
        self.pending_start = self.duration;
    }
}

pub struct Muxer {
    tracks: Vec<Track>,
    fragments: u32,
    /// Bytes produced so far, not counting the reserved space.
    written: u64,
}

impl Muxer {
    /// Returns the muxer and the first bytes to write.
    pub fn new(formats: Vec<Format>) -> (Self, Vec<u8>) {
        let mut m = Self { tracks: formats.into_iter().map(Track::new).collect(), fragments: 0, written: 0 };
        let head = m.moov(None);
        m.written = head.len() as u64;
        (m, head)
    }

    /// `duration` is in the track's own units.
    pub fn push(&mut self, track: usize, data: &[u8], duration: u32, key: bool) {
        self.tracks[track].push(data, duration, key);
    }

    /// What follows on this track looks different. Call it right after [`Self::cut`].
    pub fn set_format(&mut self, track: usize, format: Format) {
        let t = &mut self.tracks[track];
        debug_assert!(t.pending.is_empty());
        t.current = t.formats.iter().position(|f| *f == format).unwrap_or_else(|| {
            t.formats.push(format);
            t.formats.len() - 1
        });
    }

    pub fn format(&self, track: usize) -> &Format {
        let t = &self.tracks[track];
        &t.formats[t.current]
    }

    pub fn pending_bytes(&self) -> usize {
        self.tracks.iter().map(|t| t.pending_data.len()).sum()
    }

    /// Duration of everything pushed to a track so far.
    pub fn duration_ms(&self) -> u64 {
        let ms = |t: &Track| {
            let pending: u64 = t.pending.iter().map(|s| s.duration as u64).sum();
            (t.duration + pending) * 1_000 / t.scale() as u64
        };
        self.tracks.first().map_or(0, ms)
    }

    /// Everything pushed since the last cut, as one fragment.
    pub fn cut(&mut self) -> Vec<u8> {
        if self.tracks.iter().all(|t| t.pending.is_empty()) {
            return vec![];
        }
        self.fragments += 1;
        // The size of `moof` must be known to point past it, so build it twice.
        let size = self.moof(0).len();
        let mut out = self.moof(size);
        let data: usize = self.pending_bytes();
        out.extend((data as u32 + 8).to_be_bytes());
        out.extend(b"mdat");
        let mut offset = self.written + out.len() as u64;
        for t in &mut self.tracks {
            out.extend_from_slice(&t.pending_data);
            let len = t.pending_data.len() as u64;
            t.commit(offset);
            offset += len;
        }
        self.written += out.len() as u64;
        out
    }

    fn moof(&self, size: usize) -> Vec<u8> {
        let mut out = vec![];
        put(&mut out, b"moof", |b| {
            full(b, b"mfhd", 0, 0, |b| u32_(b, self.fragments));
            let mut at = size as u32 + 8;
            for (i, t) in self.tracks.iter().enumerate().filter(|(_, t)| !t.pending.is_empty()) {
                put(b, b"traf", |b| {
                    // default-base-is-moof
                    full(b, b"tfhd", 0, 0x02_0000, |b| u32_(b, i as u32 + 1));
                    full(b, b"tfdt", 1, 0, |b| u64_(b, t.pending_start));
                    // data offset, then duration, size and flags for each sample
                    full(b, b"trun", 0, 0x701, |b| {
                        u32_(b, t.pending.len() as u32);
                        u32_(b, at);
                        for s in &t.pending {
                            u32_(b, s.duration);
                            u32_(b, s.size);
                            u32_(b, if s.key { 0x0200_0000 } else { 0x0101_0000 });
                        }
                    });
                });
                at += t.pending_data.len() as u32;
            }
        });
        out
    }

    /// `index_at` is the position of the first fragment byte in the finished file. Without it,
    /// an empty index for a file made of fragments.
    fn moov(&self, index_at: Option<u64>) -> Vec<u8> {
        let mut out = vec![];
        let shown = |t: &Track| {
            let delay = if let Format::Aac { delay, .. } = &t.formats[0] { *delay as u64 } else { 0 };
            t.duration.saturating_sub(delay) * 1_000 / t.scale() as u64
        };
        let total = self.tracks.iter().map(shown).max().unwrap_or(0);
        put(&mut out, b"moov", |b| {
            full(b, b"mvhd", 1, 0, |b| {
                b.extend([0; 16]);
                u32_(b, 1_000);
                u64_(b, total);
                u32_(b, 0x1_0000);
                u16_(b, 0x100);
                b.extend([0; 10]);
                matrix(b);
                b.extend([0; 24]);
                u32_(b, self.tracks.len() as u32 + 1);
            });
            for (i, t) in self.tracks.iter().enumerate() {
                trak(b, i as u32 + 1, t, shown(t), index_at);
            }
            if index_at.is_none() {
                put(b, b"mvex", |b| {
                    for i in 0..self.tracks.len() {
                        full(b, b"trex", 0, 0, |b| {
                            u32_(b, i as u32 + 1);
                            u32_(b, 1);
                            b.extend([0; 12]);
                        });
                    }
                });
            }
        });
        out
    }

    /// What to put in front of the finished file. `kept` is the length of the reserved area if
    /// it has been written already, and then the result has exactly that length. The second
    /// value goes at the very end of the file.
    pub fn finish(&self, kept: Option<usize>) -> (Vec<u8>, Vec<u8>) {
        let ftyp = file_type();
        let mut mdat = vec![];
        u32_(&mut mdat, 1);
        mdat.extend(b"mdat");
        u64_(&mut mdat, self.written + 16);
        let Some(kept) = kept else {
            // The index's length doesn't depend on the offsets in it.
            let start = ftyp.len() + self.moov(Some(0)).len() + mdat.len();
            return ([ftyp, self.moov(Some(start as u64)), mdat].concat(), vec![]);
        };
        let moov = self.moov(Some(kept as u64));
        let used = ftyp.len() + mdat.len();
        // Either an exact fit or enough room for the padding's own header.
        if used + moov.len() + 8 <= kept || used + moov.len() == kept {
            let pad = free(kept - used - moov.len());
            ([ftyp, moov, pad, mdat].concat(), vec![])
        } else {
            ([ftyp, free(kept - used), mdat].concat(), moov)
        }
    }

    pub fn len(&self) -> u64 {
        self.written
    }
}

/// The start of a file while it is being recorded.
pub fn reserved_head() -> Vec<u8> {
    let ftyp = file_type();
    let pad = free(RESERVED - ftyp.len());
    [ftyp, pad].concat()
}

/// Also the first part of an HLS initialisation segment.
pub fn file_type() -> Vec<u8> {
    let mut out = vec![];
    put(&mut out, b"ftyp", |b| {
        b.extend(b"isom");
        u32_(b, 0x200);
        b.extend(b"isomiso6avc1mp41");
    });
    out
}

fn free(len: usize) -> Vec<u8> {
    if len == 0 {
        return vec![];
    }
    let mut out = vec![0; len];
    out[..4].copy_from_slice(&(len as u32).to_be_bytes());
    out[4..8].copy_from_slice(b"free");
    out
}

fn put(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend([0; 4]);
    out.extend(kind);
    body(out);
    let len = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&len.to_be_bytes());
}

fn full(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    put(out, kind, |b| {
        u32_(b, (version as u32) << 24 | flags);
        body(b);
    });
}

fn u16_(b: &mut Vec<u8>, v: u16) {
    b.extend(v.to_be_bytes());
}
fn u32_(b: &mut Vec<u8>, v: u32) {
    b.extend(v.to_be_bytes());
}
fn u64_(b: &mut Vec<u8>, v: u64) {
    b.extend(v.to_be_bytes());
}

fn matrix(b: &mut Vec<u8>) {
    for v in [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000] {
        u32_(b, v);
    }
}

fn trak(b: &mut Vec<u8>, id: u32, t: &Track, shown_ms: u64, index_at: Option<u64>) {
    let video = t.is_video();
    put(b, b"trak", |b| {
        full(b, b"tkhd", 1, 3, |b| {
            b.extend([0; 16]);
            u32_(b, id);
            u32_(b, 0);
            u64_(b, shown_ms);
            b.extend([0; 12]);
            u16_(b, if video { 0 } else { 0x100 });
            u16_(b, 0);
            matrix(b);
            let size = |f: &Format| match f {
                Format::H264 { width, height, .. } => (*width, *height),
                _ => (0, 0),
            };
            // Players scale other sizes to the largest.
            let (w, h) = t.formats.iter().map(size).max().expect("at least one");
            u32_(b, w << 16);
            u32_(b, h << 16);
        });
        if let Format::Aac { delay, .. } = &t.formats[0] {
            // Skip the silence that the encoder puts first, or sound would lag the picture.
            put(b, b"edts", |b| {
                full(b, b"elst", 1, 0, |b| {
                    u32_(b, 1);
                    u64_(b, if index_at.is_some() { shown_ms } else { 0 });
                    u64_(b, *delay as u64);
                    u32_(b, 0x1_0000);
                });
            });
        }
        put(b, b"mdia", |b| {
            full(b, b"mdhd", 1, 0, |b| {
                b.extend([0; 16]);
                u32_(b, t.scale());
                u64_(b, t.duration);
                u16_(b, 0x55c4); // language: undetermined
                u16_(b, 0);
            });
            full(b, b"hdlr", 0, 0, |b| {
                u32_(b, 0);
                b.extend(if video { b"vide" } else { b"soun" });
                b.extend([0; 12]);
                b.extend(if video { b"Video\0" } else { b"Sound\0" });
            });
            put(b, b"minf", |b| {
                if video {
                    full(b, b"vmhd", 0, 1, |b| b.extend([0; 8]));
                } else {
                    full(b, b"smhd", 0, 0, |b| b.extend([0; 4]));
                }
                put(b, b"dinf", |b| {
                    full(b, b"dref", 0, 0, |b| {
                        u32_(b, 1);
                        full(b, b"url ", 0, 1, |_| {});
                    });
                });
                put(b, b"stbl", |b| sample_table(b, t, index_at));
            });
        });
    });
}

fn sample_table(b: &mut Vec<u8>, t: &Track, index_at: Option<u64>) {
    full(b, b"stsd", 0, 0, |b| {
        u32_(b, t.formats.len() as u32);
        t.formats.iter().for_each(|f| sample_entry(b, f));
    });
    let indexed = index_at.is_some();
    full(b, b"stts", 0, 0, |b| {
        let list = if indexed { &t.durations[..] } else { &[] };
        u32_(b, list.len() as u32);
        for (n, d) in list {
            u32_(b, *n);
            u32_(b, *d);
        }
    });
    if indexed && t.is_video() {
        full(b, b"stss", 0, 0, |b| {
            u32_(b, t.keys.len() as u32);
            t.keys.iter().for_each(|k| u32_(b, *k));
        });
    }
    full(b, b"stsc", 0, 0, |b| {
        let mut runs: Vec<(u32, u32, u32)> = vec![];
        for (i, c) in t.chunks.iter().enumerate().filter(|_| indexed) {
            let format = c.format as u32 + 1;
            if runs.last().is_none_or(|(_, n, f)| (*n, *f) != (c.samples, format)) {
                runs.push((i as u32 + 1, c.samples, format));
            }
        }
        u32_(b, runs.len() as u32);
        for (first, samples, format) in runs {
            u32_(b, first);
            u32_(b, samples);
            u32_(b, format);
        }
    });
    full(b, b"stsz", 0, 0, |b| {
        u32_(b, 0);
        let sizes = if indexed { &t.sizes[..] } else { &[] };
        u32_(b, sizes.len() as u32);
        sizes.iter().for_each(|s| u32_(b, *s));
    });
    full(b, b"co64", 0, 0, |b| {
        let chunks = if indexed { &t.chunks[..] } else { &[] };
        u32_(b, chunks.len() as u32);
        chunks.iter().for_each(|c| u64_(b, c.offset + index_at.unwrap_or(0)));
    });
}

fn sample_entry(b: &mut Vec<u8>, format: &Format) {
    match format {
        Format::H264 { width, height, colours, sps, pps } => put(b, b"avc1", |b| {
            b.extend([0, 0, 0, 0, 0, 0, 0, 1]);
            b.extend([0; 16]);
            u16_(b, *width as u16);
            u16_(b, *height as u16);
            u32_(b, 0x48_0000);
            u32_(b, 0x48_0000);
            u32_(b, 0);
            u16_(b, 1);
            b.extend([0; 32]);
            u16_(b, 24);
            u16_(b, 0xffff);
            put(b, b"avcC", |b| {
                b.extend([1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
                u16_(b, sps.len() as u16);
                b.extend(sps);
                b.push(1);
                u16_(b, pps.len() as u16);
                b.extend(pps);
                if !matches!(sps[1], 66 | 77 | 88) {
                    // 4:2:0 at 8 bits, no extensions
                    b.extend([0xfd, 0xf8, 0xf8, 0]);
                }
            });
            put(b, b"colr", |b| {
                b.extend(b"nclx");
                let c = colours;
                [c.primaries, c.transfer, c.matrix].iter().for_each(|v| u16_(b, *v as u16));
                b.push((c.full_range as u8) << 7);
            });
        }),
        Format::Aac { rate, config, bitrate, .. } => put(b, b"mp4a", |b| {
            b.extend([0, 0, 0, 0, 0, 0, 0, 1]);
            b.extend([0; 8]);
            u16_(b, 2);
            u16_(b, 16);
            u32_(b, 0);
            u32_(b, rate << 16);
            full(b, b"esds", 0, 0, |b| {
                let specific = config.len() as u8;
                b.extend([3, 23 + specific, 0, 0, 0]);
                b.extend([4, 15 + specific, 0x40, 0x15, 0, 0, 0]);
                u32_(b, *bitrate);
                u32_(b, *bitrate);
                b.extend([5, specific]);
                b.extend(config);
                b.extend([6, 1, 2]);
            });
        }),
    }
}

/// Splits data with start codes into units.
pub fn units(annex_b: &[u8]) -> impl Iterator<Item = &[u8]> {
    openh264::nal_units(annex_b).map(|n| {
        let start = n.iter().position(|b| *b == 1).map_or(0, |p| p + 1);
        // Units never end in zero; those belong to the next start code.
        let end = n.iter().rposition(|b| *b != 0).map_or(start, |p| p + 1);
        &n[start..end.max(start)]
    })
}

/// H.264 as stored in MP4: lengths instead of start codes. Parameter sets belong in the header.
/// With `keep_sets` they stay in the data too, for files whose header couldn't be completed.
pub fn to_length_prefixed(annex_b: &[u8], keep_sets: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    let wanted = |kind| match kind {
        7 | 8 => keep_sets,
        9 => false,
        _ => true,
    };
    for nal in units(annex_b).filter(|n| n.first().is_some_and(|b| wanted(b & 31))) {
        u32_(&mut out, nal.len() as u32);
        out.extend(nal);
    }
    out
}

/// The sequence and picture parameter sets of a keyframe.
pub fn parameter_sets(annex_b: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let find = |kind| units(annex_b).find(|n| n.first().is_some_and(|b| b & 31 == kind));
    Some((find(7).filter(|s| s.len() > 3)?.to_vec(), find(8)?.to_vec()))
}

/// Picture size, after cropping, and colours from a sequence parameter set.
pub fn picture_info(sps: &[u8]) -> Option<(u32, u32, ColourSpace)> {
    // Undo the escaping of start codes.
    let mut data = Vec::with_capacity(sps.len());
    for (i, b) in sps.iter().enumerate() {
        if !(*b == 3 && i >= 2 && sps[i - 2..i] == [0, 0]) {
            data.push(*b);
        }
    }
    let mut r = Bits { data: &data, at: 32 };
    let profile = *data.get(1)?;
    r.ue()?;
    let mut chroma = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            return None; // scaling lists, which no browser sends
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.ue()?;
            r.ue()?;
            for _ in 0..r.ue()?.min(255) {
                r.ue()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.bit()?;
    let width = (r.ue()? + 1) * 16;
    let map_height = (r.ue()? + 1) * 16;
    let frames_only = r.bit()?;
    if frames_only == 0 {
        r.bit()?;
    }
    r.bit()?;
    let height = map_height * (2 - frames_only);
    let (mut crop_x, mut crop_y) = (0, 0);
    if r.bit()? == 1 {
        let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let (unit_x, unit_y) = match chroma {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        crop_x = left.checked_add(right)?.checked_mul(unit_x)?;
        crop_y = top.checked_add(bottom)?.checked_mul(unit_y * (2 - frames_only))?;
    }
    let colours = r.colours().unwrap_or(BT601);
    Some((width.checked_sub(crop_x)?, height.checked_sub(crop_y)?, colours))
}

/// Reads the variable-length numbers in H.264 headers.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// The start of the part about usability. `None` if it leaves the colours open.
    fn colours(&mut self) -> Option<ColourSpace> {
        if self.bit()? == 0 {
            return None;
        }
        if self.bit()? == 1 && self.byte()? == 255 {
            self.at += 32; // shape of the pixels
        }
        if self.bit()? == 1 {
            self.bit()?; // overscan
        }
        if self.bit()? == 0 {
            return None;
        }
        self.at += 3;
        let full_range = self.bit()? == 1;
        if self.bit()? == 0 {
            return Some(ColourSpace { full_range, ..BT601 });
        }
        let (primaries, transfer, matrix) = (self.byte()?, self.byte()?, self.byte()?);
        Some(ColourSpace { primaries, transfer, matrix, full_range })
    }
    fn byte(&mut self) -> Option<u8> {
        (0..8).try_fold(0, |v, _| Some(v << 1 | self.bit()? as u8))
    }
    fn bit(&mut self) -> Option<u32> {
        let b = *self.data.get(self.at / 8)? >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(b as u32)
    }
    /// Exponential Golomb. Limited to what sizes need.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 20 {
                return None;
            }
        }
        let mut v = 1;
        for _ in 0..zeros {
            v = v << 1 | self.bit()?;
        }
        Some(v - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formats() -> Vec<Format> {
        vec![
            Format::H264 {
                width: 64,
                height: 64,
                colours: BT601,
                sps: vec![0x67, 66, 0, 10],
                pps: vec![0x68, 1],
            },
            Format::Aac { rate: 48_000, config: vec![0x11, 0x90], delay: 2_048, bitrate: 128_000 },
        ]
    }

    /// Top-level boxes as `(kind, start, length)`.
    fn boxes(data: &[u8]) -> Vec<(String, usize, usize)> {
        let (mut out, mut at) = (vec![], 0);
        while at < data.len() {
            let n = |r: std::ops::Range<usize>| data[r].iter().fold(0u64, |v, b| v << 8 | *b as u64) as usize;
            let kind = String::from_utf8(data[at + 4..at + 8].to_vec()).unwrap();
            let len = if n(at..at + 4) == 1 { n(at + 8..at + 16) } else { n(at..at + 4) };
            assert!(len >= 8 && at + len <= data.len(), "{kind} at {at} has length {len}");
            out.push((kind, at, len));
            at += len;
        }
        out
    }

    fn record(seconds: usize) -> (Muxer, Vec<u8>) {
        let (mut m, mut body) = Muxer::new(formats());
        for s in 0..seconds {
            for f in 0..30u8 {
                m.push(0, &[s as u8, f, 0xaa], 3_000, f == 0);
            }
            for f in 0..47u8 {
                m.push(1, &[s as u8, f, 0xbb, 0xbb], 1_024, true);
            }
            body.extend(m.cut());
        }
        assert_eq!(m.len(), body.len() as u64);
        (m, body)
    }

    fn check_offsets(m: &Muxer, file: &[u8], start: u64) {
        for (t, mark) in m.tracks.iter().zip([0xaa, 0xbb]) {
            let mut sizes = t.sizes.iter();
            for (s, c) in t.chunks.iter().enumerate() {
                let mut at = (c.offset + start) as usize;
                for f in 0..c.samples {
                    let sample = &file[at..at + *sizes.next().unwrap() as usize];
                    assert_eq!(sample[..3], [s as u8, f as u8, mark]);
                    at += sample.len();
                }
            }
        }
    }

    #[test]
    fn an_unfinished_file_is_a_chain_of_fragments() {
        let (_, body) = record(2);
        let file = [reserved_head(), body].concat();
        let kinds: Vec<String> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(kinds, ["ftyp", "free", "moov", "moof", "mdat", "moof", "mdat"]);
        assert_eq!(reserved_head().len(), RESERVED);
    }

    #[test]
    fn finishing_only_replaces_the_beginning() {
        let (m, body) = record(3);
        let (head, tail) = m.finish(Some(RESERVED));
        assert_eq!((head.len(), tail.len()), (RESERVED, 0));
        let file = [head, body].concat();
        let kinds: Vec<String> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(kinds, ["ftyp", "moov", "free", "mdat"]);
        check_offsets(&m, &file, RESERVED as u64);
    }

    #[test]
    fn a_small_file_wastes_no_space() {
        let (m, body) = record(1);
        let (head, _) = m.finish(None);
        assert!(head.len() < 3_000);
        let start = head.len() as u64;
        let file = [head, body].concat();
        let kinds: Vec<String> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(kinds, ["ftyp", "moov", "mdat"]);
        check_offsets(&m, &file, start);
    }

    #[test]
    fn an_index_that_does_not_fit_goes_last() {
        let (m, body) = record(3);
        let (head, tail) = m.finish(Some(500));
        assert_eq!(head.len(), 500);
        let file = [head, body, tail].concat();
        let kinds: Vec<String> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(kinds, ["ftyp", "free", "mdat", "moov"]);
        check_offsets(&m, &file, 500);
    }

    #[test]
    fn annex_b_conversion() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 0, 0, 1, 0x65, 5, 6];
        assert_eq!(parameter_sets(&data), Some((vec![0x67, 1, 2, 3], vec![0x68, 4])));
        assert_eq!(to_length_prefixed(&data, false), [0, 0, 0, 3, 0x65, 5, 6]);
        assert!(to_length_prefixed(&data, true).starts_with(&[0, 0, 0, 4, 0x67, 1]));
    }

    #[test]
    fn sizes_are_read_from_headers() {
        use openh264::encoder::{Encoder, EncoderConfig, Profile};
        use openh264::formats::YUVSlices;
        for profile in [Profile::Baseline, Profile::High] {
            for (w, h) in [(640, 360), (1280, 720), (1920, 1080), (360, 640), (322, 182)] {
                let config = EncoderConfig::new().profile(profile);
                let api = meetkit_openh264::openh264().unwrap();
                let mut e = Encoder::with_api_config(api, config).unwrap();
                let (y, c) = (vec![128u8; w * h], vec![128u8; w * h / 4]);
                let p = YUVSlices::new((&y, &c, &c), (w, h), (w, w / 2, w / 2));
                let (sps, _) = parameter_sets(&e.encode(&p).unwrap().to_vec()).unwrap();
                assert_eq!(picture_info(&sps), Some((w as u32, h as u32, BT601)));
            }
        }
        assert_eq!(picture_info(&[0x67, 0x42]), None);
    }
}
