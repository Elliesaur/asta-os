//! Drawing into the shadow canvas, always clipped to a damage rectangle.

use crate::display::Rect;

pub const TITLE_H: i32 = 26;
pub const BORDER: i32 = 1;
const CLOSE: i32 = 18;

pub struct Canvas {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
    background: Vec<u32>,
}

fn blend(dst: u32, src: u32) -> u32 {
    let a = src >> 24;
    match a {
        255 => src | 0xff00_0000,
        0 => dst,
        _ => {
            let mix = |shift: u32| -> u32 {
                let s = (src >> shift) & 0xff;
                let d = (dst >> shift) & 0xff;
                // s*a + d*(255-a), /255: fits easily in u32.
                (s.saturating_mul(a).saturating_add(d.saturating_mul(255u32.saturating_sub(a))) / 255) << shift
            };
            0xff00_0000 | mix(16) | mix(8) | mix(0)
        }
    }
}

impl Canvas {
    pub fn new(w: u32, h: u32) -> Canvas {
        let n = usize::try_from(w.saturating_mul(h)).unwrap_or(0);
        let mut background = Vec::with_capacity(n);
        // A quiet vertical gradient: night blue to teal.
        for y in 0..h {
            let t = y.saturating_mul(255).checked_div(h).unwrap_or(0);
            let lerp = |a: u32, b: u32| (a.saturating_mul(255u32.saturating_sub(t)).saturating_add(b.saturating_mul(t))) / 255;
            let c = 0xff00_0000 | (lerp(0x1b, 0x23) << 16) | (lerp(0x26, 0x4a) << 8) | lerp(0x38, 0x5a);
            background.extend(std::iter::repeat_n(c, usize::try_from(w).unwrap_or(0)));
        }
        Canvas { w, h, px: background.clone(), background }
    }

    fn index(&self, x: u32, y: u32) -> usize {
        usize::try_from(y.saturating_mul(self.w).saturating_add(x)).unwrap_or(usize::MAX)
    }

    pub fn clear(&mut self, clip: Rect) {
        let c = clip.clip(self.w, self.h);
        for y in c.y..c.y.saturating_add(c.h) {
            let (a, b) = (self.index(c.x, y), self.index(c.x.saturating_add(c.w), y));
            if let (Some(dst), Some(src)) = (self.px.get_mut(a..b), self.background.get(a..b)) {
                dst.copy_from_slice(src);
            }
        }
    }

    pub fn fill(&mut self, r: Rect, color: u32, clip: Rect) {
        let r = intersect(r, clip).clip(self.w, self.h);
        for y in r.y..r.y.saturating_add(r.h) {
            let (a, b) = (self.index(r.x, y), self.index(r.x.saturating_add(r.w), y));
            if let Some(row) = self.px.get_mut(a..b) {
                row.fill(color);
            }
        }
    }

    /// Copy `src` (sw x sh, ARGB) with its top-left at (x, y).
    #[allow(clippy::too_many_arguments, reason = "a blit is naturally position, image, size, mode and clip")]
    pub fn blit(&mut self, x: i32, y: i32, src: &[u32], sw: u32, sh: u32, opaque: bool, clip: Rect) {
        let dest = Rect::new(x, y, i32::try_from(sw).unwrap_or(0), i32::try_from(sh).unwrap_or(0));
        let r = intersect(dest, clip).clip(self.w, self.h);
        for row in r.y..r.y.saturating_add(r.h) {
            let sy = i64::from(row).saturating_sub(i64::from(y));
            let sx = i64::from(r.x).saturating_sub(i64::from(x));
            let (Ok(sy), Ok(sx)) = (u32::try_from(sy), u32::try_from(sx)) else { continue };
            let s0 = usize::try_from(sy.saturating_mul(sw).saturating_add(sx)).unwrap_or(usize::MAX);
            let Some(srow) = src.get(s0..s0.saturating_add(usize::try_from(r.w).unwrap_or(0))) else { continue };
            let d0 = self.index(r.x, row);
            let Some(drow) = self.px.get_mut(d0..d0.saturating_add(srow.len())) else { continue };
            if opaque {
                for (d, s) in drow.iter_mut().zip(srow) {
                    *d = s | 0xff00_0000;
                }
            } else {
                for (d, s) in drow.iter_mut().zip(srow) {
                    *d = blend(*d, *s);
                }
            }
        }
    }

    /// Window frame: a title bar with a close button, and a thin border.
    /// (x, y) is the top-left of the client's content.
    pub fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, focused: bool, clip: Rect) {
        let bar = if focused { 0xff3b_6ea5 } else { 0xff55_5b66 };
        let edge = 0xff16_1a20;
        let outer = Rect::new(x.saturating_sub(BORDER), y.saturating_sub(TITLE_H).saturating_sub(BORDER), w.saturating_add(2 * BORDER), h.saturating_add(TITLE_H).saturating_add(2 * BORDER));
        self.fill(outer, edge, clip);
        self.fill(Rect::new(x, y.saturating_sub(TITLE_H), w, TITLE_H), bar, clip);
        let (bx, by) = close_button(x, y, w);
        self.fill(Rect::new(bx, by, CLOSE, CLOSE), 0xffc0_392b, clip);
        // An X: two diagonals.
        for i in 4..CLOSE.saturating_sub(4) {
            for (px, py) in [(bx.saturating_add(i), by.saturating_add(i)), (bx.saturating_add(CLOSE.saturating_sub(1).saturating_sub(i)), by.saturating_add(i))] {
                self.fill(Rect::new(px, py, 2, 1), 0xffff_ffff, clip);
            }
        }
    }

    /// A glyph's coverage in `color` at pen position (x, baseline).
    pub fn glyph(&mut self, b: &gui::font::Bitmap, x: i32, baseline: i32, color: u32, clip: Rect) {
        let (ox, oy) = (x.saturating_add(b.left), baseline.saturating_sub(b.top));
        for (row, line) in b.alpha.chunks(b.width.max(1)).enumerate() {
            let y = oy.saturating_add(i32::try_from(row).unwrap_or(i32::MAX));
            for (col, a) in line.iter().enumerate() {
                let px = ox.saturating_add(i32::try_from(col).unwrap_or(i32::MAX));
                if *a == 0 || px < 0 || y < 0 {
                    continue;
                }
                let (ux, uy) = (px.unsigned_abs(), y.unsigned_abs());
                let inside = ux >= clip.x && ux < clip.x.saturating_add(clip.w) && uy >= clip.y && uy < clip.y.saturating_add(clip.h) && ux < self.w && uy < self.h;
                if inside {
                    let i = self.index(ux, uy);
                    if let Some(d) = self.px.get_mut(i) {
                        *d = gui::draw::mix(*d, color, *a);
                    }
                }
            }
        }
    }

    /// The pointer: a white arrow with a dark outline.
    pub fn cursor(&mut self, x: i32, y: i32, clip: Rect) {
        const ARROW: [&str; 16] = [
            "X", "XX", "X.X", "X..X", "X...X", "X....X", "X.....X", "X......X", "X.......X", "X........X", "X.....XXXXX", "X..X..X", "X.X X..X", "XX  X..X", "X    X..X", "     XXX",
        ];
        for (dy, row) in (0i32..).zip(ARROW.iter()) {
            for (dx, c) in (0i32..).zip(row.chars()) {
                let color = match c {
                    'X' => 0xff10_1010,
                    '.' => 0xffff_ffff,
                    _ => continue,
                };
                self.fill(Rect::new(x.saturating_add(dx), y.saturating_add(dy), 1, 1), color, clip);
            }
        }
    }
}

/// Top-left of a window's close button, given its content origin and width.
pub fn close_button(x: i32, y: i32, w: i32) -> (i32, i32) {
    (x.saturating_add(w).saturating_sub(CLOSE).saturating_sub(4), y.saturating_sub(TITLE_H).saturating_add((TITLE_H - CLOSE) / 2))
}

pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.w).min(b.x.saturating_add(b.w));
    let y1 = a.y.saturating_add(a.h).min(b.y.saturating_add(b.h));
    Rect { x: x0, y: y0, w: x1.saturating_sub(x0), h: y1.saturating_sub(y0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_and_clipping() {
        assert_eq!(blend(0xff00_0000, 0xffff_ffff), 0xffff_ffff);
        assert_eq!(blend(0xff12_3456, 0x00ff_ffff), 0xff12_3456);
        let mut c = Canvas::new(10, 10);
        let all = Rect { x: 0, y: 0, w: 10, h: 10 };
        c.fill(Rect::new(-5, -5, 8, 8), 0xffff_0000, all);
        assert_eq!(c.px.first(), Some(&0xffff_0000));
        assert_ne!(c.px.get(33), Some(&0xffff_0000), "(3,3) is outside the 3x3 that survived clipping");
        // Blitting far outside the canvas touches nothing and doesn't panic.
        c.blit(1_000_000, -1_000_000, &[0; 4], 2, 2, true, all);
    }
}
