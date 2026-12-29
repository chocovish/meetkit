//! Names and initials. Each is drawn once and kept.

use std::path::Path;

use cosmic_text::{Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap, fontdb};
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::canvas::Overlay;

/// Loading fonts takes a while, so all recordings share them.
pub struct Fonts(Mutex<Option<(FontSystem, SwashCache)>>);

impl Fonts {
    /// Fonts installed on the system, plus those in `dir`.
    pub fn load(dir: Option<&Path>) -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        if db.is_empty() {
            // Minimal containers have fonts but no configuration that says where.
            db.load_fonts_dir("/usr/share/fonts");
        }
        if let Some(dir) = dir {
            db.load_fonts_dir(dir);
        }
        const PREFERRED: [&str; 6] =
            ["Noto Sans", "Inter", "Segoe UI", "Helvetica Neue", "Arial", "DejaVu Sans"];
        let has = |name: &str| db.faces().any(|f| f.families.iter().any(|(n, _)| n == name));
        if let Some(name) = PREFERRED.into_iter().find(|n| has(n)) {
            db.set_sans_serif_family(name);
        }
        let count = db.len();
        if count == 0 {
            warn!("no fonts found: recordings won't show names");
            return Self(Mutex::new(None));
        }
        info!(count, "fonts loaded");
        let system = FontSystem::new_with_locale_and_db("en-US".into(), db);
        Self(Mutex::new(Some((system, SwashCache::new()))))
    }

    /// Text as an opacity map with its size. `None` if it can't be drawn.
    fn draw(&self, text: &str, size: f32, max_width: f32, bold: bool) -> Option<(u32, u32, Vec<u8>)> {
        let mut fonts = self.0.lock();
        let (system, cache) = fonts.as_mut()?;
        // Glyphs of long-gone names would pile up in a server that runs for months.
        if cache.image_cache.len() > 4_000 {
            *cache = SwashCache::new();
        }
        let mut buffer = Buffer::new(system, Metrics::relative(size, 1.35));
        buffer.set_wrap(system, Wrap::None);
        let attrs = Attrs::new().weight(if bold { Weight::BOLD } else { Weight::MEDIUM });
        // Leave out what no font has, such as emoji, rather than draw empty boxes.
        buffer.set_text(system, text, &attrs, Shaping::Advanced);
        buffer.shape_until_scroll(system, false);
        let glyphs = buffer.layout_runs().flat_map(|r| r.glyphs.iter());
        let missing: Vec<_> = glyphs.filter(|g| g.glyph_id == 0).map(|g| g.start..g.end).collect();
        let known = text.char_indices().filter(|(i, _)| !missing.iter().any(|m| m.contains(i)));
        let known: String = known.map(|(_, c)| c).collect();
        let text = known.split_whitespace().collect::<Vec<_>>().join(" ");

        let mut shown = text.clone();
        let width = loop {
            buffer.set_text(system, &shown, &attrs, Shaping::Advanced);
            buffer.shape_until_scroll(system, false);
            let width = buffer.layout_runs().map(|r| r.line_w).fold(0.0, f32::max);
            if width <= max_width {
                break width;
            }
            // Too long: drop characters until it fits.
            let keep = shown.trim_end_matches('…').chars().count();
            let keep = (keep as f32 * max_width / width) as usize;
            let next: String = text.chars().take(keep.saturating_sub(1)).collect();
            if next.is_empty() {
                return None;
            }
            shown = format!("{}…", next.trim_end());
        };
        let (w, h) = (width.ceil() as u32 + 2, (size * 1.35).ceil() as u32);
        let mut alpha = vec![0u8; (w * h) as usize];
        buffer.draw(system, cache, Color::rgb(255, 255, 255), |x, y, _, _, c| {
            if (0..w as i32).contains(&x) && (0..h as i32).contains(&y) {
                let a = &mut alpha[(y as u32 * w + x as u32) as usize];
                *a = (*a).max(c.a());
            }
        });
        (width > 0.0).then_some((w, h, alpha))
    }

    /// A name on a dark pill.
    pub fn label(&self, name: &str, size: f32, max_width: f32) -> Option<Overlay> {
        let pad = (size * 0.55) as u32;
        let (tw, th, alpha) = self.draw(name, size, max_width - 2.0 * pad as f32, false)?;
        let (w, h) = ((tw + pad * 2 + 1) & !1, (th + pad / 2 + 1) & !1);
        let radius = h as f32 * 0.3;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let (tx, ty) = (x.wrapping_sub(pad), y.wrapping_sub(pad / 4));
                let t = if tx < tw && ty < th { alpha[(ty * tw + tx) as usize] } else { 0 };
                let pill = coverage(x, y, w, h, radius) * 0.6;
                let t = t as f32 / 255.0;
                let a = t + pill * (1.0 - t);
                let white = if a > 0.0 { (t / a * 255.0) as u8 } else { 0 };
                rgba.extend([white, white, white, (a * 255.0) as u8]);
            }
        }
        Some(Overlay::from_rgba(w, h, &rgba))
    }

    /// A coloured circle with initials, for people without a camera.
    pub fn avatar(&self, identity: &str, name: &str, diameter: u32) -> Overlay {
        let d = diameter.max(16) & !1;
        let color = color_for(identity);
        let text = self.draw(&initials(name), d as f32 * 0.4, d as f32 * 0.9, true);
        let mut rgba = Vec::with_capacity((d * d * 4) as usize);
        for y in 0..d {
            for x in 0..d {
                let t = text.as_ref().map_or(0, |(w, h, alpha)| {
                    let tx = (x + w / 2).wrapping_sub(d / 2);
                    let ty = (y + h / 2).wrapping_sub(d / 2);
                    if tx < *w && ty < *h { alpha[(ty * w + tx) as usize] } else { 0 }
                });
                let mix = |c: u8| (c as u32 + (255 - c as u32) * t as u32 / 255) as u8;
                let a = coverage(x, y, d, d, d as f32 / 2.0);
                rgba.extend([mix(color[0]), mix(color[1]), mix(color[2]), (a * 255.0) as u8]);
            }
        }
        Overlay::from_rgba(d, d, &rgba)
    }
}

/// How much of a pixel lies inside a rounded rectangle.
fn coverage(x: u32, y: u32, w: u32, h: u32, r: f32) -> f32 {
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let dx = (r - px).max(px - (w as f32 - r)).max(0.0);
    let dy = (r - py).max(py - (h as f32 - r)).max(0.0);
    (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0)
}

/// First letters of the first and last word.
fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let first = words.next().and_then(|w| w.chars().next());
    let last = words.next_back().and_then(|w| w.chars().next());
    first.into_iter().chain(last).flat_map(char::to_uppercase).collect()
}

/// The same person always gets the same colour.
fn color_for(identity: &str) -> [u8; 3] {
    const COLORS: [[u8; 3]; 8] = [
        [0x3b, 0x6e, 0xa8],
        [0x2f, 0x7d, 0x6b],
        [0x8a, 0x5a, 0x2b],
        [0x7a, 0x4a, 0x8f],
        [0xa0, 0x45, 0x55],
        [0x4d, 0x74, 0x35],
        [0x55, 0x5f, 0xa5],
        [0x8c, 0x4f, 0x74],
    ];
    let hash = identity.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    COLORS[(hash % 8) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_come_from_the_first_and_last_word() {
        assert_eq!(initials("ann"), "A");
        assert_eq!(initials("  Ann Marie  Lee "), "AL");
        assert_eq!(initials("अनिल कुमार"), "अक");
        assert_eq!(initials(""), "");
    }

    #[test]
    fn labels_fit_whatever_the_name() {
        let fonts = Fonts::load(None);
        if fonts.0.lock().is_none() {
            return; // a machine without fonts
        }
        let long = "A very long name indeed ".repeat(20);
        for name in ["Ann", "অনিল কুমার দাস", "अनिल कुमार", "李小龍", "👩‍💻 Dev", long.as_str()]
        {
            let Some(l) = fonts.label(name, 28.0, 400.0) else {
                // Chinese fonts are large, so small machines often have none.
                assert_eq!(name, "李小龍", "no label");
                continue;
            };
            assert!(l.width <= 402 && l.height >= 28, "{name:?}: {}x{}", l.width, l.height);
        }
        assert!(fonts.label("   ", 28.0, 400.0).is_none());
        // No font has this one.
        let size = |name| fonts.label(name, 28.0, 400.0).map(|l| (l.width, l.height));
        assert_eq!(size("Ann \u{10fffd} Lee"), size("Ann Lee"));
        assert_eq!(size("\u{10fffd}"), None);
        fonts.avatar("ann", "", 200);
    }
}
