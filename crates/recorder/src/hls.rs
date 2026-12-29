//! A live HLS stream kept in memory, for a web server or CDN to hand out.

use std::collections::VecDeque;
use std::fmt::Write;

use bytes::Bytes;
use parking_lot::Mutex;

/// Segments in the playlist. Players start about three from the end.
const LISTED: usize = 6;
/// Kept a little longer for viewers who are still fetching.
const KEPT: usize = 12;

pub struct Hls {
    state: Mutex<State>,
    bandwidth: u32,
}

#[derive(Default)]
struct State {
    init: Bytes,
    segments: VecDeque<Segment>,
    ended: bool,
}

struct Segment {
    number: u64,
    seconds: f64,
    data: Bytes,
}

impl Hls {
    pub fn new(bandwidth: u32) -> Self {
        Self { state: Mutex::default(), bandwidth }
    }

    pub(crate) fn set_init(&self, data: Vec<u8>) {
        self.state.lock().init = data.into();
    }

    pub(crate) fn push(&self, data: Vec<u8>, seconds: f64) {
        let mut s = self.state.lock();
        let number = s.segments.back().map_or(0, |x| x.number + 1);
        s.segments.push_back(Segment { number, seconds, data: data.into() });
        if s.segments.len() > KEPT {
            s.segments.pop_front();
        }
    }

    pub(crate) fn end(&self) {
        self.state.lock().ended = true;
    }

    /// A file of the stream with its content type, by name.
    pub fn file(&self, name: &str) -> Option<(Bytes, &'static str)> {
        let s = self.state.lock();
        match name {
            "live.m3u8" => {
                (!s.segments.is_empty()).then(|| (s.playlist().into(), "application/vnd.apple.mpegurl"))
            }
            "init.mp4" => (!s.init.is_empty()).then(|| (s.init.clone(), "video/mp4")),
            _ => {
                let number: u64 = name.strip_suffix(".m4s")?.parse().ok()?;
                let found = s.segments.iter().find(|x| x.number == number)?;
                Some((found.data.clone(), "video/iso.segment"))
            }
        }
    }

    pub fn bandwidth(&self) -> u32 {
        self.bandwidth
    }
}

impl State {
    fn playlist(&self) -> String {
        let skip = self.segments.len().saturating_sub(LISTED);
        let listed = || self.segments.iter().skip(skip);
        let longest = listed().map(|s| s.seconds).fold(1.0, f64::max).round();
        let first = listed().next().map_or(0, |s| s.number);
        let mut out = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{longest}\n\
             #EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-MAP:URI=\"init.mp4\"\n"
        );
        for s in listed() {
            let _ = write!(out, "#EXTINF:{:.3},\n{}.m4s\n", s.seconds, s.number);
        }
        if self.ended {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_playlist_slides_and_ends() {
        let h = Hls::new(1);
        assert!(h.file("live.m3u8").is_none());
        h.set_init(vec![1]);
        for i in 0..20 {
            h.push(vec![i], 2.0);
        }
        let text = |h: &Hls| String::from_utf8(h.file("live.m3u8").unwrap().0.to_vec()).unwrap();
        assert!(text(&h).contains("MEDIA-SEQUENCE:14\n"));
        assert!(text(&h).ends_with("#EXTINF:2.000,\n19.m4s\n"));
        assert_eq!(h.file("19.m4s").unwrap().0[..], [19]);
        assert!(h.file("8.m4s").is_some() && h.file("7.m4s").is_none());
        assert!(h.file("../x").is_none() && h.file("x.m4s").is_none());
        h.end();
        assert!(text(&h).ends_with("#EXT-X-ENDLIST\n"));
    }
}
