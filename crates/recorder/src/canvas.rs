//! Drawing on I420 pictures: full-resolution brightness and half-resolution colour.
//!
//! Staying in the format that decoders produce and encoders want avoids converting every pixel
//! to RGB and back, which would cost more than everything else here together.

use crate::layout::Rect;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

pub type Yuv = [u8; 3];

/// Browsers convert camera and screen pictures with the BT.601 matrix, so we do the same.
pub fn rgb_to_yuv(c: [u8; 3]) -> Yuv {
    let [r, g, b] = c.map(|v| v as i32);
    [
        (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8,
        (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8,
        (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8,
    ]
}

/// How numbers stand for colours, with the codes that H.264 and MP4 share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColourSpace {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    /// Brightness goes from 0 to 255 instead of 16 to 235.
    pub full_range: bool,
}

/// What everything is drawn in, and what pictures without a label are in.
pub const BT601: ColourSpace = ColourSpace { primaries: 6, transfer: 6, matrix: 6, full_range: false };

impl ColourSpace {
    /// Factors in 1/16384ths that turn (y, u, v) into BT.601, limited range: y from all three,
    /// then u and v from the last two. `None` if they are the same already.
    fn to_bt601(self) -> Option<[i32; 7]> {
        let (kr, kb) = match self.matrix {
            1 => (0.2126, 0.0722),
            9 | 10 => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        if kr == 0.299 && !self.full_range {
            return None;
        }
        let (luma, chroma) = if self.full_range { (255.0, 255.0) } else { (219.0, 224.0) };
        // Red, green and blue minus brightness, for one unit of u and v.
        let (b_u, r_v) = (2.0 * (1.0 - kb), 2.0 * (1.0 - kr));
        let kg = 1.0 - kr - kb;
        let (g_u, g_v) = (-kb * b_u / kg, -kr * r_v / kg);
        let y_u: f64 = 0.587 * g_u + 0.114 * b_u;
        let y_v: f64 = 0.299 * r_v + 0.587 * g_v;
        let (c, u, v) = (224.0 / chroma, 1.0 / (2.0 * 0.886), 1.0 / (2.0 * 0.701));
        let factors = [
            219.0 / luma,
            219.0 / chroma * y_u,
            219.0 / chroma * y_v,
            c * u * (b_u - y_u),
            c * u * -y_v,
            c * v * -y_u,
            c * v * (r_v - y_v),
        ];
        Some(factors.map(|f| (f * 16_384.0).round() as i32))
    }
}

/// A borrowed picture, straight from a decoder.
pub struct PictureRef<'a> {
    pub width: u32,
    pub height: u32,
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

impl Picture {
    pub fn new(width: u32, height: u32, c: Yuv) -> Self {
        let (w, h) = (width as usize, height as usize);
        let half = w.div_ceil(2) * h.div_ceil(2);
        Self { width, height, y: vec![c[0]; w * h], u: vec![c[1]; half], v: vec![c[2]; half] }
    }

    /// Reuses the memory already held.
    pub fn copy_from(&mut self, src: &PictureRef) {
        (self.width, self.height) = (src.width, src.height);
        let (w, h) = (src.width as usize, src.height as usize);
        let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
        let into = [(&mut self.y, w, h), (&mut self.u, hw, hh), (&mut self.v, hw, hh)];
        for (i, (dst, w, h)) in into.into_iter().enumerate() {
            dst.clear();
            for row in src.planes[i].chunks(src.strides[i]).take(h) {
                dst.extend_from_slice(&row[..w]);
            }
            dst.resize(w * h, 128);
        }
    }

    /// Change the numbers so that they mean the same colours in [`BT601`].
    pub fn convert_from(&mut self, space: ColourSpace) {
        let Some([yy, yu, yv, uu, uv, vu, vv]) = space.to_bt601() else { return };
        let black = if space.full_range { 0 } else { 16 };
        let (w, half) = (self.width as usize, self.width.div_ceil(2) as usize);
        const ROUND: i32 = 1 << 13;
        let mut shift = vec![0i32; half];
        let chroma = self.u.chunks_mut(half).zip(self.v.chunks_mut(half));
        for (two, (us, vs)) in self.y.chunks_mut(w * 2).zip(chroma) {
            for ((u, v), s) in us.iter_mut().zip(vs).zip(&mut shift) {
                let (a, b) = (*u as i32 - 128, *v as i32 - 128);
                *s = yu * a + yv * b - yy * black + ROUND + (16 << 14);
                *u = (((uu * a + uv * b + ROUND) >> 14) + 128).clamp(0, 255) as u8;
                *v = (((vu * a + vv * b + ROUND) >> 14) + 128).clamp(0, 255) as u8;
            }
            for row in two.chunks_mut(w) {
                for (pair, s) in row.chunks_mut(2).zip(&shift) {
                    for y in pair {
                        *y = ((yy * *y as i32 + s) >> 14).clamp(0, 255) as u8;
                    }
                }
            }
        }
    }

    /// Each plane with its width and how much smaller it is than the picture.
    fn planes_mut(&mut self) -> [(&mut [u8], usize, u32); 3] {
        let (w, half) = (self.width as usize, self.width.div_ceil(2) as usize);
        [(&mut self.y, w, 1), (&mut self.u, half, 2), (&mut self.v, half, 2)]
    }

    pub fn fill(&mut self, r: Rect, c: Yuv) {
        for ((plane, stride, div), v) in self.planes_mut().into_iter().zip(c) {
            let (x, w) = ((r.x / div) as usize, (r.w / div) as usize);
            let rows = plane.chunks_mut(stride).skip((r.y / div) as usize);
            for row in rows.take((r.h / div) as usize) {
                row[x..x + w].fill(v);
            }
        }
    }

    /// Lines just inside `r`.
    pub fn outline(&mut self, r: Rect, thickness: u32, c: Yuv) {
        let t = thickness;
        self.fill(Rect::new(r.x, r.y, r.w, t), c);
        self.fill(Rect::new(r.x, r.y + r.h - t, r.w, t), c);
        self.fill(Rect::new(r.x, r.y + t, t, r.h - 2 * t), c);
        self.fill(Rect::new(r.x + r.w - t, r.y + t, t, r.h - 2 * t), c);
    }

    /// Draw part of another picture, resized to `to`.
    pub fn draw(&mut self, src: &Picture, part: Rect, to: Rect, scaler: &mut Scaler) {
        let from = [&src.y, &src.u, &src.v];
        let half = src.width.div_ceil(2) as usize;
        for (i, (plane, stride, div)) in self.planes_mut().into_iter().enumerate() {
            let src_stride = if i == 0 { src.width as usize } else { half };
            let scale = |r: Rect| Rect::new(r.x / div, r.y / div, r.w / div, r.h / div);
            scaler.scale(from[i], src_stride, scale(part), plane, stride, scale(to));
        }
    }

    pub fn blend(&mut self, o: &Overlay, x: u32, y: u32) {
        let (w, h) = (self.width as usize, self.height as usize);
        for ((plane, stride, div), (color, alpha)) in
            self.planes_mut().into_iter().zip([(&o.y, &o.a), (&o.u, &o.a_half), (&o.v, &o.a_half)])
        {
            let d = div as usize;
            let (x, y) = (x as usize / d, y as usize / d);
            let (ow, oh) = (o.width as usize / d, o.height as usize / d);
            let (cols, rows) = (ow.min((w / d).saturating_sub(x)), oh.min((h / d).saturating_sub(y)));
            for r in 0..rows {
                let dst = &mut plane[(y + r) * stride + x..][..cols];
                let (c, a) = (&color[r * ow..][..cols], &alpha[r * ow..][..cols]);
                for ((d, c), a) in dst.iter_mut().zip(c).zip(a) {
                    let a = *a as u32 + (*a >> 7) as u32;
                    *d = ((*d as u32 * (256 - a) + *c as u32 * a + 128) >> 8) as u8;
                }
            }
        }
    }

    /// Paint over the corners of a tile.
    pub fn round_corners(&mut self, r: Rect, radius: u32, c: Yuv) {
        let radius = radius.min(r.w / 2).min(r.h / 2);
        for ((plane, stride, div), color) in self.planes_mut().into_iter().zip(c) {
            let (x0, y0) = ((r.x / div) as usize, (r.y / div) as usize);
            let (w, h) = ((r.w / div) as usize, (r.h / div) as usize);
            let rad = radius as f32 / div as f32;
            for dy in 0..rad.ceil() as usize {
                for dx in 0..rad.ceil() as usize {
                    let (cx, cy) = (rad - dx as f32 - 0.5, rad - dy as f32 - 0.5);
                    let outside = ((cx * cx + cy * cy).sqrt() - rad + 0.5).clamp(0.0, 1.0);
                    if outside == 0.0 || cx < 0.0 || cy < 0.0 {
                        continue;
                    }
                    let a = (outside * 256.0) as u32;
                    for (px, py) in [(dx, dy), (w - 1 - dx, dy), (dx, h - 1 - dy), (w - 1 - dx, h - 1 - dy)] {
                        let d = &mut plane[(y0 + py) * stride + x0 + px];
                        *d = ((*d as u32 * (256 - a) + color as u32 * a) >> 8) as u8;
                    }
                }
            }
        }
    }
}

/// Something with transparency: a name, a logo, an avatar.
pub struct Overlay {
    pub width: u32,
    pub height: u32,
    y: Vec<u8>,
    a: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    a_half: Vec<u8>,
}

impl Overlay {
    /// `rgba` is not premultiplied. Odd sizes lose their last row or column.
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Self {
        let stride = width as usize * 4;
        let (w, h) = (width as usize & !1, height as usize & !1);
        let (mut y, mut a) = (Vec::with_capacity(w * h), Vec::with_capacity(w * h));
        let (mut u, mut v, mut a_half) = (vec![], vec![], vec![]);
        for row in rgba.chunks_exact(stride).take(h) {
            for p in row.as_chunks::<4>().0.iter().take(w) {
                y.push(rgb_to_yuv([p[0], p[1], p[2]])[0]);
                a.push(p[3]);
            }
        }
        for two in rgba.chunks_exact(stride * 2).take(h / 2) {
            for x in 0..w / 2 {
                let at = [x * 8, x * 8 + 4, stride + x * 8, stride + x * 8 + 4];
                let total: u32 = at.iter().map(|&i| two[i + 3] as u32).sum();
                // Weigh colours by opacity, or edges pick up the colour of invisible pixels.
                let mean = |c: usize| {
                    let s: u32 = at.iter().map(|&i| two[i + c] as u32 * two[i + 3] as u32).sum();
                    (s / total.max(1)) as u8
                };
                let yuv = rgb_to_yuv([mean(0), mean(1), mean(2)]);
                u.push(yuv[1]);
                v.push(yuv[2]);
                a_half.push((total / 4) as u8);
            }
        }
        Self { width: w as u32, height: h as u32, y, a, u, v, a_half }
    }
}

/// Resizes planes. Keeps its working memory between calls.
#[derive(Default)]
pub struct Scaler {
    columns: Vec<(u32, u16)>,
    rows: [Vec<u8>; 2],
    halved: [Vec<u8>; 2],
}

impl Scaler {
    fn scale(
        &mut self,
        src: &[u8],
        src_stride: usize,
        part: Rect,
        dst: &mut [u8],
        dst_stride: usize,
        to: Rect,
    ) {
        if part.w == 0 || part.h == 0 || to.w == 0 || to.h == 0 {
            return;
        }
        let src = &src[part.y as usize * src_stride + part.x as usize..];
        let dst = &mut dst[to.y as usize * dst_stride + to.x as usize..];
        let (sw, sh) = (part.w as usize, part.h as usize);
        let (dw, dh) = (to.w as usize, to.h as usize);
        if (sw, sh) == (dw, dh) {
            for (d, s) in dst.chunks_mut(dst_stride).zip(src.chunks(src_stride)).take(dh) {
                d[..dw].copy_from_slice(&s[..dw]);
            }
            return;
        }
        // Interpolation looks at two pixels, so it would skip some when shrinking further than
        // this. Average them in pairs first.
        if sw >= dw * 2 && sh >= dh * 2 && sw > 2 && sh > 2 {
            let [mut a, mut b] = std::mem::take(&mut self.halved);
            let (mut w, mut h) = halve(src, src_stride, sw, sh, &mut a);
            while w >= dw * 2 && h >= dh * 2 && w > 2 && h > 2 {
                (w, h) = halve(&a, w, w, h, &mut b);
                std::mem::swap(&mut a, &mut b);
            }
            self.bilinear(&a, w, (w, h), dst, dst_stride, (dw, dh));
            self.halved = [a, b];
            return;
        }
        self.bilinear(src, src_stride, (sw, sh), dst, dst_stride, (dw, dh));
    }

    fn bilinear(
        &mut self,
        src: &[u8],
        src_stride: usize,
        (sw, sh): (usize, usize),
        dst: &mut [u8],
        dst_stride: usize,
        (dw, dh): (usize, usize),
    ) {
        // Position of target pixel `i` in the source, in 1/256ths, matching pixel centres.
        let position = |i: usize, s: usize, d: usize| {
            let p = ((2 * i + 1) * s * 128 / d) as i64 - 128;
            let p = p.clamp(0, (s as i64 - 1) * 256) as usize;
            (p >> 8, (p & 255) as u16)
        };
        self.columns.clear();
        self.columns.extend((0..dw).map(|x| {
            let (i, f) = position(x, sw, dw);
            // Stay in range for the pixel to the right.
            if i + 1 >= sw && sw > 1 { (i as u32 - 1, 256) } else { (i as u32, f) }
        }));
        let columns = &self.columns;
        let stretch = |row: usize, out: &mut Vec<u8>| {
            let s = &src[row * src_stride..][..sw];
            out.clear();
            if sw == dw {
                out.extend_from_slice(s);
            } else if sw == 1 {
                out.resize(dw, s[0]);
            } else {
                out.extend(columns.iter().map(|&(i, f)| {
                    let i = i as usize;
                    ((s[i] as u16 as u32 * (256 - f as u32) + s[i + 1] as u32 * f as u32 + 128) >> 8) as u8
                }));
            }
        };
        let [mut above, mut below] = std::mem::take(&mut self.rows);
        let (mut have_above, mut have_below) = (usize::MAX, usize::MAX);
        for y in 0..dh {
            let (i, f) = position(y, sh, dh);
            let next = (i + 1).min(sh - 1);
            if have_above != i {
                if have_below == i {
                    std::mem::swap(&mut above, &mut below);
                    std::mem::swap(&mut have_above, &mut have_below);
                } else {
                    stretch(i, &mut above);
                    have_above = i;
                }
            }
            if have_below != next && f > 0 {
                stretch(next, &mut below);
                have_below = next;
            }
            let out = &mut dst[y * dst_stride..][..dw];
            if f == 0 {
                out.copy_from_slice(&above);
            } else {
                let g = 256 - f;
                for ((d, a), b) in out.iter_mut().zip(&above).zip(&below) {
                    *d = ((*a as u16 * g + *b as u16 * f + 128) >> 8) as u8;
                }
            }
        }
        self.rows = [above, below];
    }
}

fn halve(src: &[u8], stride: usize, w: usize, h: usize, out: &mut Vec<u8>) -> (usize, usize) {
    let (hw, hh) = (w / 2, h / 2);
    out.clear();
    for y in 0..hh {
        let a = &src[y * 2 * stride..][..hw * 2];
        let b = &src[(y * 2 + 1) * stride..][..hw * 2];
        out.extend(
            a.as_chunks::<2>()
                .0
                .iter()
                .zip(b.as_chunks::<2>().0)
                .map(|(a, b)| ((a[0] as u16 + a[1] as u16 + b[0] as u16 + b[1] as u16 + 2) >> 2) as u8),
        );
    }
    (hw, hh)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Picture {
        let mut p = Picture::new(w, h, [0, 100, 150]);
        for y in 0..h {
            for x in 0..w {
                p.y[(y * w + x) as usize] = (x * 255 / (w - 1)) as u8;
            }
        }
        p
    }

    #[test]
    fn resizing_keeps_a_gradient_straight() {
        let src = gradient(640, 360);
        let mut s = Scaler::default();
        for (w, h) in [(640, 360), (1280, 720), (962, 542), (320, 180), (160, 90), (98, 56), (2, 2)] {
            let mut out = Picture::new(w, h, [7, 7, 7]);
            out.draw(&src, Rect::new(0, 0, 640, 360), Rect::new(0, 0, w, h), &mut s);
            for y in [0, h / 2, h - 1] {
                for x in 0..w {
                    let want = (x as f32 + 0.5) / w as f32 * 255.0;
                    let got = out.y[(y * w + x) as usize] as f32;
                    assert!((got - want).abs() < 3.0, "{w}x{h} at {x},{y}: {got} not {want}");
                }
            }
            assert!(out.u.iter().all(|v| *v == 100) && out.v.iter().all(|v| *v == 150));
        }
    }

    #[test]
    fn colours_survive_a_change_of_space() {
        // Red, green, blue, white, black, skin, as a browser labels them: (space, y, u, v).
        let rgb = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255], [0, 0, 0], [224, 172, 145]];
        for (matrix, kr, kb) in [(1, 0.2126, 0.0722), (6, 0.299, 0.114), (9, 0.2627, 0.0593)] {
            for full_range in [true, false] {
                let (black, l, c) =
                    if full_range { (0.0, 1.0, 1.0) } else { (16.0, 219.0 / 255.0, 224.0 / 255.0) };
                for colour in rgb {
                    let [r, g, b] = colour.map(|v| v as f64);
                    let y = kr * r + (1.0 - kr - kb) * g + kb * b;
                    let u = 128.0 + c * (b - y) / (2.0 * (1.0 - kb));
                    let v = 128.0 + c * (r - y) / (2.0 * (1.0 - kr));
                    let byte = |x: f64| x.round().clamp(0.0, 255.0) as u8;
                    let mut p = Picture::new(6, 3, [byte(black + l * y), byte(u), byte(v)]);
                    p.convert_from(ColourSpace { primaries: matrix, transfer: 1, matrix, full_range });
                    let want = rgb_to_yuv(colour);
                    for (plane, want) in [&p.y, &p.u, &p.v].into_iter().zip(want) {
                        let close = plane.iter().all(|x| x.abs_diff(want) <= 2);
                        assert!(close, "{colour:?} in {matrix}, {full_range}: {plane:?} not {want}");
                    }
                }
            }
        }
    }

    #[test]
    fn drawing_stays_inside_its_rectangle() {
        let src = Picture::new(64, 64, [200, 10, 10]);
        let mut out = Picture::new(100, 100, [16, 128, 128]);
        let to = Rect::new(20, 30, 40, 50);
        out.draw(&src, Rect::new(8, 8, 32, 32), to, &mut Scaler::default());
        for y in 0..100 {
            for x in 0..100 {
                let inside = (20..60).contains(&x) && (30..80).contains(&y);
                assert_eq!(out.y[y * 100 + x], if inside { 200 } else { 16 }, "{x},{y}");
                let c = out.u[y / 2 * 50 + x / 2];
                assert_eq!(c, if inside { 10 } else { 128 }, "{x},{y}");
            }
        }
    }

    #[test]
    fn overlays_blend_and_are_clipped() {
        let red = [255, 0, 0, 255].repeat(16);
        let clear = [0, 255, 0, 0].repeat(16);
        let half = [255, 255, 255, 128].repeat(16);
        let mut p = Picture::new(16, 16, [16, 128, 128]);
        p.blend(&Overlay::from_rgba(4, 4, &red), 0, 0);
        p.blend(&Overlay::from_rgba(4, 4, &clear), 4, 0);
        p.blend(&Overlay::from_rgba(4, 4, &half), 8, 0);
        p.blend(&Overlay::from_rgba(4, 4, &red), 14, 14);
        let expected = rgb_to_yuv([255, 0, 0]);
        assert_eq!([p.y[0], p.u[0], p.v[0]], expected);
        assert_eq!((p.y[4], p.u[2]), (16, 128));
        assert!((120..132).contains(&p.y[8]), "{}", p.y[8]);
        assert_eq!(p.y[255], expected[0]);
    }

    #[test]
    fn primary_colours_convert() {
        assert_eq!(rgb_to_yuv([0, 0, 0]), [16, 128, 128]);
        assert_eq!(rgb_to_yuv([255, 255, 255]), [235, 128, 128]);
        assert_eq!(rgb_to_yuv([255, 0, 0]), [82, 90, 240]);
    }
}
