//! An ARGB image to draw on: rectangles, and text from a TrueType font.

use crate::font::{Bitmap, Font};
use std::collections::HashMap;

pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
}

impl Image {
    pub fn new(w: u32, h: u32) -> Image {
        Image { w, h, px: vec![0xff00_0000; usize::try_from(w.saturating_mul(h)).unwrap_or(0)] }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        self.w = w;
        self.h = h;
        self.px = vec![0xff00_0000; usize::try_from(w.saturating_mul(h)).unwrap_or(0)];
    }

    /// Fill a rectangle (clipped to the image).
    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let (iw, ih) = (i32::try_from(self.w).unwrap_or(0), i32::try_from(self.h).unwrap_or(0));
        let (x0, y0) = (x.clamp(0, iw), y.clamp(0, ih));
        let (x1, y1) = (x.saturating_add(w).clamp(0, iw), y.saturating_add(h).clamp(0, ih));
        for row in y0..y1 {
            let start = usize::try_from(row.saturating_mul(iw).saturating_add(x0)).unwrap_or(0);
            let end = usize::try_from(row.saturating_mul(iw).saturating_add(x1)).unwrap_or(0);
            if let Some(span) = self.px.get_mut(start..end) {
                span.fill(color);
            }
        }
    }

    /// A rectangle with a 1-pixel border.
    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, fill: u32, border: u32) {
        self.fill(x, y, w, h, border);
        self.fill(x.saturating_add(1), y.saturating_add(1), w.saturating_sub(2), h.saturating_sub(2), fill);
    }

    /// Draw a glyph's coverage in `color` with its pen position at (x, baseline).
    pub fn glyph(&mut self, b: &Bitmap, x: i32, baseline: i32, color: u32) {
        let (iw, ih) = (i32::try_from(self.w).unwrap_or(0), i32::try_from(self.h).unwrap_or(0));
        let (ox, oy) = (x.saturating_add(b.left), baseline.saturating_sub(b.top));
        for (row, line) in b.alpha.chunks(b.width.max(1)).enumerate() {
            let y = oy.saturating_add(i32::try_from(row).unwrap_or(i32::MAX));
            if y < 0 || y >= ih {
                continue;
            }
            for (col, a) in line.iter().enumerate() {
                let px = ox.saturating_add(i32::try_from(col).unwrap_or(i32::MAX));
                if *a == 0 || px < 0 || px >= iw {
                    continue;
                }
                let i = usize::try_from(y.saturating_mul(iw).saturating_add(px)).unwrap_or(usize::MAX);
                if let Some(d) = self.px.get_mut(i) {
                    *d = mix(*d, color, *a);
                }
            }
        }
    }
}

/// Blend `color` over `dst` with coverage `a`.
pub fn mix(dst: u32, color: u32, a: u8) -> u32 {
    let a = u32::from(a);
    let ch = |s: u32| -> u32 {
        let (c, d) = ((color >> s) & 0xff, (dst >> s) & 0xff);
        (c.saturating_mul(a).saturating_add(d.saturating_mul(255u32.saturating_sub(a))) / 255) << s
    };
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

/// A font at one size, with rendered glyphs cached.
pub struct Text {
    pub font: Font,
    pub size: f32,
    cache: HashMap<char, (Bitmap, f32)>,
    pub ascent: f32,
    pub line: f32,
}

impl Text {
    pub fn new(font: Font, size: f32) -> Text {
        let (ascent, _descent, line) = font.metrics(size);
        Text { font, size, cache: HashMap::new(), ascent, line }
    }

    fn glyph(&mut self, c: char) -> (Bitmap, f32) {
        if let Some(g) = self.cache.get(&c) {
            return g.clone();
        }
        let id = self.font.glyph_index(c);
        let g = (self.font.render(id, self.size, 0.0), self.font.advance(id, self.size));
        if self.cache.len() < 4096 {
            self.cache.insert(c, g.clone());
        }
        g
    }

    /// Width of a string in pixels.
    pub fn measure(&mut self, s: &str) -> f32 {
        s.chars().map(|c| self.glyph(c).1).sum()
    }

    /// Draw a string with its pen starting at (x, baseline). Returns the end x.
    pub fn draw(&mut self, img: &mut Image, s: &str, x: f32, baseline: i32, color: u32) -> f32 {
        let mut pen = x;
        for c in s.chars() {
            let (b, adv) = self.glyph(c);
            #[allow(clippy::cast_possible_truncation, reason = "pen positions are small screen coordinates")]
            img.glyph(&b, pen.round() as i32, baseline, color);
            pen += adv;
        }
        pen
    }
}
