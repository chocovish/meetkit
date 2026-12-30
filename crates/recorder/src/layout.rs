//! Decides where everyone goes. Pure arithmetic, no pictures.

use meetkit_protocol::{Fit, Layout, PresenterPosition, TileContent, TrackSource};

/// More tiles than this are too small to be worth showing.
const MAX_GRID: usize = 25;
const MAX_STRIP: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
    /// Colour is stored at half resolution, so edges must be even.
    fn even(self) -> Self {
        let (x, y) = (self.x & !1, self.y & !1);
        Self { x, y, w: (self.x + self.w - x) & !1, h: (self.y + self.h - y) & !1 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum What {
    Camera,
    Screen,
}

impl What {
    pub fn source(self) -> TrackSource {
        match self {
            Self::Camera => TrackSource::Camera,
            Self::Screen => TrackSource::ScreenShare,
        }
    }
}

/// Someone who can be shown.
#[derive(Debug, Clone, Default)]
pub struct Person {
    pub identity: String,
    /// Has a camera picture, not just a name.
    pub camera: bool,
    pub screen: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    /// Index into the people given to [`arrange`].
    pub person: usize,
    pub what: What,
    pub rect: Rect,
    pub fit: Fit,
    /// Drawn on top of another tile, so with square corners and a thin edge.
    pub floating: bool,
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
}

impl Frame {
    fn gap(&self) -> u32 {
        (self.width.min(self.height) / 90).max(2) & !1
    }
    fn full(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

/// People must be in display order. `active` is whoever is (or was last) talking.
pub fn arrange(
    layout: &Layout,
    frame: &Frame,
    people: &[Person],
    active: Option<usize>,
    spotlight: Option<usize>,
) -> Vec<Tile> {
    let main = spotlight.or(active).or_else(|| people.iter().position(|p| p.camera));
    let main = main.or(if people.is_empty() { None } else { Some(0) });
    let sharing = spotlight.filter(|&i| people[i].screen).or_else(|| people.iter().position(|p| p.screen));
    let find = |id: &str| people.iter().position(|p| p.identity == id);
    let camera = |person, rect| tile(person, What::Camera, rect, Fit::Cover);
    let screen = |person, rect| tile(person, What::Screen, rect, Fit::Contain);

    match layout {
        // Slides in a small tile are unreadable, so sharing takes over the large area.
        Layout::Grid | Layout::Speaker if sharing.is_some() => {
            let s = sharing.expect("checked");
            let others = strip_order(people, main, None);
            with_strip(frame, screen(s, frame.full()), others)
        }
        Layout::Grid => grid(frame, &visible_first(people, active)),
        Layout::Speaker => match main {
            Some(m) => with_strip(frame, camera(m, frame.full()), strip_order(people, None, Some(m))),
            None => vec![],
        },
        Layout::SingleSpeaker => match (sharing, main) {
            (Some(s), _) => vec![screen(s, frame.full())],
            (None, Some(m)) => vec![camera(m, frame.full())],
            _ => vec![],
        },
        Layout::Pinned { identity } => find(identity).map(|p| camera(p, frame.full())).into_iter().collect(),
        Layout::Presentation { presenter } => match (sharing, main) {
            (Some(s), _) => {
                // The one who shares is presenting, unless someone is in the spotlight.
                let who = spotlight.unwrap_or(s);
                presentation(frame, s, who, people[who].camera, *presenter)
            }
            (None, Some(m)) => vec![camera(m, frame.full())],
            _ => vec![],
        },
        Layout::SideBySide { left, right } => {
            let mut free = visible_first(people, None).into_iter();
            let mut pick = |id: &Option<String>, other: &Option<String>| match id {
                Some(id) => find(id),
                None => free.find(|&i| Some(&people[i].identity) != other.as_ref()),
            };
            let l = pick(left, right);
            let r = pick(right, left).filter(|r| Some(*r) != l);
            match (l, r) {
                (Some(l), Some(r)) => {
                    let gap = frame.gap();
                    let w = (frame.width - gap) / 2;
                    let h = frame.height;
                    vec![
                        camera(l, Rect::new(0, 0, w, h).even()),
                        camera(r, Rect::new(frame.width - w, 0, w, h).even()),
                    ]
                }
                (Some(one), None) | (None, Some(one)) => vec![camera(one, frame.full())],
                _ => vec![],
            }
        }
        Layout::Custom { tiles } => {
            let mut used: Vec<usize> = tiles
                .iter()
                .filter_map(|t| match &t.content {
                    TileContent::Participant { identity } => find(identity),
                    TileContent::ActiveSpeaker => main,
                    _ => None,
                })
                .collect();
            used.dedup();
            let rest: Vec<usize> =
                visible_first(people, None).into_iter().filter(|i| !used.contains(i)).collect();
            let mut out: Vec<Tile> = vec![];
            for t in tiles {
                let (w, h) = (frame.width as f32, frame.height as f32);
                let (x, y) = ((t.x * w).round() as u32, (t.y * h).round() as u32);
                let right = (((t.x + t.width) * w).round() as u32).min(frame.width);
                let bottom = (((t.y + t.height) * h).round() as u32).min(frame.height);
                let rect = Rect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y)).even();
                if rect.w < 16 || rect.h < 16 {
                    continue;
                }
                let who = match &t.content {
                    TileContent::Participant { identity } => find(identity).map(|p| (p, What::Camera)),
                    TileContent::ActiveSpeaker => main.map(|p| (p, What::Camera)),
                    TileContent::ScreenShare => sharing.map(|p| (p, What::Screen)),
                    TileContent::Index { index } => rest.get(*index as usize).map(|p| (*p, What::Camera)),
                };
                if let Some((person, what)) = who {
                    let floating = out.iter().any(|o| o.rect.overlaps(&rect));
                    out.push(Tile { person, what, rect, fit: t.fit, floating });
                }
            }
            out
        }
    }
}

fn tile(person: usize, what: What, rect: Rect, fit: Fit) -> Tile {
    Tile { person, what, rect, fit, floating: false }
}

/// Everyone, in order. When there are too many, those with a camera and the speaker go first.
fn visible_first(people: &[Person], active: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..people.len()).collect();
    if order.len() > MAX_GRID {
        order.sort_by_key(|&i| (Some(i) != active, !people[i].camera));
        order.truncate(MAX_GRID);
        order.sort();
    }
    order
}

fn strip_order(people: &[Person], first: Option<usize>, skip: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..people.len()).filter(|i| Some(*i) != skip).collect();
    if order.len() > MAX_STRIP {
        order.sort_by_key(|&i| (Some(i) != first, !people[i].camera));
        order.truncate(MAX_STRIP);
        order.sort();
    }
    order
}

/// Equal 16:9 tiles, as large as they fit, centred.
fn grid(frame: &Frame, who: &[usize]) -> Vec<Tile> {
    let n = who.len() as u32;
    match n {
        0 => return vec![],
        1 => return vec![tile(who[0], What::Camera, frame.full(), Fit::Cover)],
        _ => {}
    }
    let gap = frame.gap();
    let size = |cols: u32| {
        let rows = n.div_ceil(cols);
        let w = (frame.width - gap * (cols + 1)) / cols;
        let h = (frame.height - gap * (rows + 1)) / rows;
        let w = w.min(h * 16 / 9);
        (w & !1, (w * 9 / 16) & !1)
    };
    let cols = (1..=n).max_by_key(|&c| (size(c).0, std::cmp::Reverse(c))).expect("n > 0");
    let (w, h) = size(cols);
    let rows = n.div_ceil(cols);
    let top = (frame.height - (h * rows + gap * (rows - 1))) / 2;
    who.iter()
        .enumerate()
        .map(|(i, &person)| {
            let (row, col) = (i as u32 / cols, i as u32 % cols);
            let in_row = if row == rows - 1 { n - cols * (rows - 1) } else { cols };
            let left = (frame.width - (w * in_row + gap * (in_row - 1))) / 2;
            let rect = Rect::new(left + col * (w + gap), top + row * (h + gap), w, h).even();
            tile(person, What::Camera, rect, Fit::Cover)
        })
        .collect()
}

/// One large tile and small ones beside it, or below it in portrait.
fn with_strip(frame: &Frame, mut main: Tile, others: Vec<usize>) -> Vec<Tile> {
    if others.is_empty() {
        return vec![main];
    }
    let gap = frame.gap();
    let n = others.len() as u32;
    let mut out = vec![];
    if frame.width >= frame.height {
        // Wide enough for four, narrower when there are more.
        let h_max = (frame.height - gap * (n + 1)) / n;
        let w = (frame.width / 5).min(h_max * 16 / 9) & !1;
        let h = (w * 9 / 16) & !1;
        main.rect = Rect::new(gap, gap, frame.width - w - gap * 3, frame.height - gap * 2).even();
        let top = (frame.height - (h * n + gap * (n - 1))) / 2;
        for (i, person) in others.into_iter().enumerate() {
            let rect = Rect::new(frame.width - w - gap, top + i as u32 * (h + gap), w, h).even();
            out.push(tile(person, What::Camera, rect, Fit::Cover));
        }
    } else {
        let w_max = (frame.width - gap * (n + 1)) / n;
        let h = (frame.height / 5).min(w_max * 4 / 3) & !1;
        let w = w_max.min(h * 16 / 9) & !1;
        main.rect = Rect::new(gap, gap, frame.width - gap * 2, frame.height - h - gap * 3).even();
        let left = (frame.width - (w * n + gap * (n - 1))) / 2;
        for (i, person) in others.into_iter().enumerate() {
            let rect = Rect::new(left + i as u32 * (w + gap), frame.height - h - gap, w, h).even();
            out.push(tile(person, What::Camera, rect, Fit::Cover));
        }
    }
    out.insert(0, main);
    out
}

fn presentation(
    frame: &Frame,
    sharer: usize,
    presenter: usize,
    has_camera: bool,
    position: PresenterPosition,
) -> Vec<Tile> {
    use PresenterPosition::*;
    let slides = |rect| tile(sharer, What::Screen, rect, Fit::Contain);
    if position == Hidden || !has_camera {
        return vec![slides(frame.full())];
    }
    let gap = frame.gap();
    if position == Side {
        let w = (frame.width / 4) & !1;
        let h = (w * 9 / 16) & !1;
        let main = Rect::new(gap, gap, frame.width - w - gap * 3, frame.height - gap * 2).even();
        let side = Rect::new(frame.width - w - gap, gap, w, h).even();
        return vec![slides(main), tile(presenter, What::Camera, side, Fit::Cover)];
    }
    let w = (frame.width / 5) & !1;
    let h = (w * 9 / 16) & !1;
    let margin = gap * 2;
    let x = if matches!(position, BottomLeft | TopLeft) { margin } else { frame.width - w - margin };
    let y = if matches!(position, TopLeft | TopRight) { margin } else { frame.height - h - margin };
    let mut pip = tile(presenter, What::Camera, Rect::new(x, y, w, h).even(), Fit::Cover);
    pip.floating = true;
    vec![slides(frame.full()), pip]
}

/// What to do with a picture whose shape differs from its tile: `(source part, target)`.
pub fn place(src: (u32, u32), rect: Rect, fit: Fit) -> (Rect, Rect) {
    let (sw, sh) = (src.0 as u64, src.1 as u64);
    let (dw, dh) = (rect.w as u64, rect.h as u64);
    // The share of the picture that stays visible when it fills the tile.
    let (wide, tall) = (sw * dh, sh * dw);
    let visible = wide.min(tall) as f64 / wide.max(tall) as f64;
    // Filling a wide tile with a phone's upright picture would leave only a nose.
    if fit == Fit::Cover && visible >= 0.55 {
        let part = if wide > tall {
            let w = (sh * dw / dh) as u32 & !1;
            Rect::new(((src.0 - w) / 2) & !1, 0, w, src.1)
        } else {
            let h = (sw * dh / dw) as u32 & !1;
            Rect::new(0, ((src.1 - h) / 2) & !1, src.0, h)
        };
        return (part, rect);
    }
    let (w, h) =
        if wide > tall { (rect.w, (dw * sh / sw) as u32 & !1) } else { ((dh * sw / sh) as u32 & !1, rect.h) };
    let (w, h) = (w.max(2), h.max(2));
    let target = Rect::new(rect.x + (((rect.w - w) / 2) & !1), rect.y + (((rect.h - h) / 2) & !1), w, h);
    (Rect::new(0, 0, src.0, src.1), target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meetkit_protocol::CustomTile;

    const HD: Frame = Frame { width: 1920, height: 1080 };

    fn people(n: usize) -> Vec<Person> {
        (0..n).map(|i| Person { identity: format!("p{i}"), camera: true, screen: false }).collect()
    }

    fn check(tiles: &[Tile], frame: &Frame) {
        for (i, t) in tiles.iter().enumerate() {
            let r = t.rect;
            assert!(r.x + r.w <= frame.width && r.y + r.h <= frame.height, "{r:?} leaves the frame");
            assert!([r.x, r.y, r.w, r.h].iter().all(|v| v % 2 == 0), "{r:?} is odd");
            assert!(r.w >= 16 && r.h >= 16, "{r:?} is tiny");
            for o in &tiles[..i] {
                assert!(t.floating || !t.rect.overlaps(&o.rect), "{r:?} covers {:?}", o.rect);
            }
        }
    }

    #[test]
    fn every_layout_fits_every_frame() {
        let mut layouts = vec![
            Layout::Grid,
            Layout::Speaker,
            Layout::SingleSpeaker,
            Layout::Pinned { identity: "p0".into() },
            Layout::SideBySide { left: None, right: None },
        ];
        use PresenterPosition::*;
        for presenter in [BottomRight, BottomLeft, TopRight, TopLeft, Side, Hidden] {
            layouts.push(Layout::Presentation { presenter });
        }
        for (width, height) in [(1920, 1080), (1280, 720), (1080, 1920), (640, 640), (160, 160)] {
            let frame = Frame { width, height };
            for n in 0..60 {
                for sharing in [false, true] {
                    let mut people = people(n);
                    if let Some(p) = people.last_mut() {
                        p.screen = sharing;
                    }
                    for l in &layouts {
                        let t = arrange(l, &frame, &people, (n > 2).then_some(2), None);
                        if width > 160 {
                            check(&t, &frame);
                        }
                        assert_eq!(t.is_empty(), n == 0, "{l:?} {n}");
                    }
                }
            }
        }
    }

    #[test]
    fn grid_shapes() {
        let shape = |n| {
            let t = arrange(&Layout::Grid, &HD, &people(n), None, None);
            let row = t.iter().filter(|x| x.rect.y == t[0].rect.y).count();
            (row, t.len())
        };
        assert_eq!(shape(1), (1, 1));
        assert_eq!(shape(4), (2, 4));
        assert_eq!(shape(9), (3, 9));
        assert_eq!(shape(12), (4, 12));
        assert_eq!(shape(100), (5, 25));
        // The last row is centred.
        let t = arrange(&Layout::Grid, &HD, &people(3), None, None);
        assert_eq!(t[2].rect.x + t[2].rect.w / 2, 960);
    }

    #[test]
    fn a_crowded_grid_keeps_the_speaker_and_cameras() {
        let mut p = people(40);
        for q in &mut p[..20] {
            q.camera = false;
        }
        let shown: Vec<usize> =
            arrange(&Layout::Grid, &HD, &p, Some(3), None).iter().map(|t| t.person).collect();
        assert!(shown.contains(&3) && (20..40).all(|i| shown.contains(&i)));
    }

    #[test]
    fn the_talker_is_large_and_listed_once() {
        let t = arrange(&Layout::Speaker, &HD, &people(4), Some(2), None);
        assert_eq!((t[0].person, t.len()), (2, 4));
        assert!(t[1..].iter().all(|x| x.person != 2 && x.rect.w < t[0].rect.w / 3));
        // A moderator's spotlight wins over whoever talks.
        let t = arrange(&Layout::Speaker, &HD, &people(4), Some(2), Some(1));
        assert_eq!(t[0].person, 1);
    }

    #[test]
    fn slides_take_the_large_area() {
        let mut p = people(3);
        p[1].screen = true;
        for l in [Layout::Grid, Layout::Speaker] {
            let t = arrange(&l, &HD, &p, Some(0), None);
            assert_eq!((t[0].person, t[0].what, t.len()), (1, What::Screen, 4));
        }
        let l = Layout::Presentation { presenter: PresenterPosition::BottomRight };
        let t = arrange(&l, &HD, &p, Some(0), None);
        assert_eq!((t.len(), t[1].person, t[1].floating), (2, 1, true));
        assert!(t[1].rect.x > 960 && t[1].rect.y > 540);
        // Without a camera there is nobody to put in the corner.
        p[1].camera = false;
        assert_eq!(arrange(&l, &HD, &p, Some(0), None).len(), 1);
    }

    #[test]
    fn side_by_side_never_repeats_someone() {
        let l = Layout::SideBySide { left: Some("p1".into()), right: None };
        let t = arrange(&l, &HD, &people(3), None, None);
        assert_eq!((t[0].person, t[1].person), (1, 0));
        let l = Layout::SideBySide { left: None, right: Some("p0".into()) };
        let t = arrange(&l, &HD, &people(3), None, None);
        assert_eq!((t[0].person, t[1].person), (1, 0));
    }

    #[test]
    fn custom_tiles_fill_with_whoever_is_left() {
        let at = |x, content| CustomTile { x, y: 0.0, width: 0.25, height: 0.5, content, fit: Fit::Cover };
        let l = Layout::Custom {
            tiles: vec![
                at(0.0, TileContent::Participant { identity: "p1".into() }),
                at(0.25, TileContent::Index { index: 0 }),
                at(0.5, TileContent::Index { index: 1 }),
                at(0.75, TileContent::ScreenShare),
            ],
        };
        let t = arrange(&l, &HD, &people(3), None, None);
        assert_eq!(t.iter().map(|t| t.person).collect::<Vec<_>>(), [1, 0, 2]);
        check(&t, &HD);
    }

    #[test]
    fn pictures_are_cropped_only_when_little_is_lost() {
        let wide = Rect::new(100, 0, 640, 360);
        assert_eq!(place((1280, 720), wide, Fit::Cover), (Rect::new(0, 0, 1280, 720), wide));
        // 4:3 loses its top and bottom.
        assert_eq!(place((640, 480), wide, Fit::Cover), (Rect::new(0, 60, 640, 360), wide));
        // An upright phone is shown whole.
        let (part, target) = place((720, 1280), wide, Fit::Cover);
        assert_eq!(part, Rect::new(0, 0, 720, 1280));
        assert_eq!((target.w, target.h, target.x), (202, 360, 318));
        let (_, target) = place((1920, 1200), Rect::new(0, 0, 1920, 1080), Fit::Contain);
        assert_eq!((target.w, target.h), (1728, 1080));
    }
}
