#![allow(clippy::arithmetic_side_effects, clippy::indexing_slicing, reason = "geometry on bitmaps capped at 2048x2048 and font tables read through checked helpers; overflow checks stay on in release, so a slip aborts the app instead of corrupting memory")]

//! A TrueType font engine: parse the tables we need, turn glyph outlines into
//! anti-aliased coverage maps.
//!
//! Fonts are untrusted input as far as this code is concerned: every read is
//! bounds-checked, composite glyphs are depth-limited, and point counts are
//! capped, so a broken font draws nothing instead of crashing an app.

use std::collections::HashMap;

pub struct Font {
    data: Vec<u8>,
    units_per_em: f32,
    loca_long: bool,
    num_glyphs: u16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    num_hmetrics: u16,
    tables: HashMap<[u8; 4], (usize, usize)>,
    cmap: Cmap,
}

enum Cmap {
    Format4 { offset: usize },
    Format12 { offset: usize },
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*d.get(at)?, *d.get(at.checked_add(1)?)?]))
}
fn i16_at(d: &[u8], at: usize) -> Option<i16> {
    u16_at(d, at).map(|v| i16::from_be_bytes(v.to_be_bytes()))
}
fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([*d.get(at)?, *d.get(at.checked_add(1)?)?, *d.get(at.checked_add(2)?)?, *d.get(at.checked_add(3)?)?]))
}
fn usz(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// A glyph's coverage: `width` x `height` alpha values (0-255), positioned at
/// (left, top) relative to the pen position on the baseline (top is up).
#[derive(Clone, Default)]
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub alpha: Vec<u8>,
}

impl Font {
    pub fn load(path: &str) -> Result<Font, String> {
        let data = std::fs::read(path).map_err(|e| format!("{}: {}", path, e))?;
        Font::parse(data).ok_or_else(|| format!("{}: not a TrueType font we can read", path))
    }

    pub fn parse(data: Vec<u8>) -> Option<Font> {
        if data.len() > 64 * 1024 * 1024 {
            return None;
        }
        let num_tables = u16_at(&data, 4)?;
        let mut tables = HashMap::new();
        for i in 0..usize::from(num_tables.min(64)) {
            let rec = i.checked_mul(16)?.checked_add(12)?;
            let tag: [u8; 4] = data.get(rec..rec.checked_add(4)?)?.try_into().ok()?;
            let (off, len) = (usz(u32_at(&data, rec.checked_add(8)?)?), usz(u32_at(&data, rec.checked_add(12)?)?));
            if off.checked_add(len)? > data.len() {
                return None;
            }
            tables.insert(tag, (off, len));
        }
        let head = tables.get(b"head")?.0;
        let maxp = tables.get(b"maxp")?.0;
        let hhea = tables.get(b"hhea")?.0;
        tables.get(b"hmtx")?;
        tables.get(b"loca")?;
        tables.get(b"glyf")?;
        let cmap_off = tables.get(b"cmap")?.0;
        // Prefer a full-Unicode (format 12) subtable, then BMP (format 4).
        let mut cmap = None;
        for i in 0..usize::from(u16_at(&data, cmap_off.checked_add(2)?)?.min(32)) {
            let rec = cmap_off.checked_add(4)?.checked_add(i.checked_mul(8)?)?;
            let (platform, encoding) = (u16_at(&data, rec)?, u16_at(&data, rec.checked_add(2)?)?);
            let sub = cmap_off.checked_add(usz(u32_at(&data, rec.checked_add(4)?)?))?;
            let unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
            match (unicode, u16_at(&data, sub)) {
                (true, Some(12)) => cmap = Some(Cmap::Format12 { offset: sub }),
                (true, Some(4)) if cmap.is_none() => cmap = Some(Cmap::Format4 { offset: sub }),
                _ => {}
            }
        }
        Some(Font {
            units_per_em: f32::from(u16_at(&data, head.checked_add(18)?)?.max(16)),
            loca_long: i16_at(&data, head.checked_add(50)?)? == 1,
            num_glyphs: u16_at(&data, maxp.checked_add(4)?)?,
            ascender: i16_at(&data, hhea.checked_add(4)?)?,
            descender: i16_at(&data, hhea.checked_add(6)?)?,
            line_gap: i16_at(&data, hhea.checked_add(8)?)?,
            num_hmetrics: u16_at(&data, hhea.checked_add(34)?)?,
            tables,
            cmap: cmap?,
            data,
        })
    }

    pub fn scale(&self, px: f32) -> f32 {
        px / self.units_per_em
    }

    /// (ascent, descent, line height) in pixels at `px`.
    pub fn metrics(&self, px: f32) -> (f32, f32, f32) {
        let s = self.scale(px);
        let (a, d, g) = (f32::from(self.ascender) * s, f32::from(self.descender) * s, f32::from(self.line_gap) * s);
        (a, d, a - d + g)
    }

    pub fn glyph_index(&self, c: char) -> u16 {
        let code = u32::from(c);
        let d = &self.data;
        let found = match self.cmap {
            Cmap::Format12 { offset } => (|| {
                let n = usz(u32_at(d, offset.checked_add(12)?)?).min(100_000);
                // Groups are sorted: binary search.
                let (mut lo, mut hi) = (0usize, n);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let g = offset.checked_add(16)?.checked_add(mid.checked_mul(12)?)?;
                    let (start, end, first) = (u32_at(d, g)?, u32_at(d, g.checked_add(4)?)?, u32_at(d, g.checked_add(8)?)?);
                    if code < start {
                        hi = mid;
                    } else if code > end {
                        lo = mid.checked_add(1)?;
                    } else {
                        return u16::try_from(first.checked_add(code - start)?).ok();
                    }
                }
                None
            })(),
            Cmap::Format4 { offset } => (|| {
                let code = u16::try_from(code).ok()?;
                let segs = usize::from(u16_at(d, offset.checked_add(6)?)? / 2);
                let ends = offset.checked_add(14)?;
                let starts = ends.checked_add(segs.checked_mul(2)?)?.checked_add(2)?;
                let deltas = starts.checked_add(segs.checked_mul(2)?)?;
                let ranges = deltas.checked_add(segs.checked_mul(2)?)?;
                for i in 0..segs.min(10_000) {
                    let end = u16_at(d, ends.checked_add(i * 2)?)?;
                    if code > end {
                        continue;
                    }
                    let start = u16_at(d, starts.checked_add(i * 2)?)?;
                    if code < start {
                        return None;
                    }
                    let delta = u16_at(d, deltas.checked_add(i * 2)?)?;
                    let range_at = ranges.checked_add(i * 2)?;
                    let range = u16_at(d, range_at)?;
                    if range == 0 {
                        return Some(code.wrapping_add(delta));
                    }
                    let at = range_at.checked_add(usize::from(range))?.checked_add(usize::from(code - start) * 2)?;
                    let g = u16_at(d, at)?;
                    return (g != 0).then_some(g.wrapping_add(delta));
                }
                None
            })(),
        };
        found.filter(|g| *g < self.num_glyphs).unwrap_or(0)
    }

    /// Horizontal advance in pixels.
    pub fn advance(&self, glyph: u16, px: f32) -> f32 {
        let hmtx = self.tables.get(b"hmtx").map(|t| t.0).unwrap_or(0);
        let i = glyph.min(self.num_hmetrics.saturating_sub(1));
        let adv = u16_at(&self.data, hmtx.saturating_add(usize::from(i) * 4)).unwrap_or(0);
        f32::from(adv) * self.scale(px)
    }

    fn glyph_range(&self, glyph: u16) -> Option<(usize, usize)> {
        let (loca, _) = *self.tables.get(b"loca")?;
        let (glyf, glyf_len) = *self.tables.get(b"glyf")?;
        let g = usize::from(glyph);
        let (a, b) = if self.loca_long {
            (usz(u32_at(&self.data, loca.checked_add(g * 4)?)?), usz(u32_at(&self.data, loca.checked_add(g * 4 + 4)?)?))
        } else {
            (usize::from(u16_at(&self.data, loca.checked_add(g * 2)?)?) * 2, usize::from(u16_at(&self.data, loca.checked_add(g * 2 + 2)?)?) * 2)
        };
        if a >= b || b > glyf_len {
            return None; // empty glyph (space) or broken
        }
        Some((glyf.checked_add(a)?, b - a))
    }

    /// The outline as closed contours of (x, y, on_curve) points, font units.
    fn outline(&self, glyph: u16, depth: u32, out: &mut Vec<Vec<(f32, f32, bool)>>, transform: [f32; 6]) -> Option<()> {
        if depth > 8 || out.len() > 1000 {
            return None;
        }
        let Some((at, _len)) = self.glyph_range(glyph) else { return Some(()) };
        let d = &self.data;
        let contours = i16_at(d, at)?;
        let apply = |x: f32, y: f32| (transform[0] * x + transform[2] * y + transform[4], transform[1] * x + transform[3] * y + transform[5]);
        if contours >= 0 {
            let n = usize::try_from(contours).ok()?;
            let mut ends = Vec::with_capacity(n);
            for i in 0..n {
                ends.push(usize::from(u16_at(d, at.checked_add(10 + i * 2)?)?));
            }
            let points = ends.last().map(|e| e + 1).unwrap_or(0);
            if points > 10_000 {
                return None;
            }
            let ins_len = usize::from(u16_at(d, at.checked_add(10 + n * 2)?)?);
            let mut p = at.checked_add(12 + n * 2)?.checked_add(ins_len)?;
            let mut flags = Vec::with_capacity(points);
            while flags.len() < points {
                let f = *d.get(p)?;
                p += 1;
                flags.push(f);
                if f & 8 != 0 {
                    let repeat = *d.get(p)?;
                    p += 1;
                    for _ in 0..repeat {
                        flags.push(f);
                    }
                }
            }
            flags.truncate(points);
            let mut read_coords = |short_bit: u8, same_bit: u8| -> Option<Vec<i32>> {
                let mut v = 0i32;
                let mut out = Vec::with_capacity(points);
                for f in &flags {
                    if f & short_bit != 0 {
                        let dv = i32::from(*d.get(p)?);
                        p += 1;
                        v = if f & same_bit != 0 { v + dv } else { v - dv };
                    } else if f & same_bit == 0 {
                        v += i32::from(i16_at(d, p)?);
                        p += 2;
                    }
                    out.push(v);
                }
                Some(out)
            };
            let xs = read_coords(2, 16)?;
            let ys = read_coords(4, 32)?;
            let mut start = 0usize;
            for end in ends {
                let mut c = Vec::new();
                for i in start..=end.min(points.saturating_sub(1)) {
                    #[allow(clippy::cast_precision_loss, reason = "font coordinates are 16-bit")]
                    let (x, y) = apply(*xs.get(i)? as f32, *ys.get(i)? as f32);
                    c.push((x, y, flags.get(i)? & 1 != 0));
                }
                if c.len() >= 2 {
                    out.push(c);
                }
                start = end + 1;
            }
        } else {
            // Composite: other glyphs, each moved/scaled.
            let mut p = at.checked_add(10)?;
            loop {
                let flags = u16_at(d, p)?;
                let sub = u16_at(d, p + 2)?;
                p += 4;
                let (dx, dy) = if flags & 1 != 0 {
                    let r = (f32::from(i16_at(d, p)?), f32::from(i16_at(d, p + 2)?));
                    p += 4;
                    r
                } else {
                    let r = (f32::from(i8::from_be_bytes([*d.get(p)?])), f32::from(i8::from_be_bytes([*d.get(p + 1)?])));
                    p += 2;
                    r
                };
                let f2 = |at: usize| -> Option<f32> { Some(f32::from(i16_at(d, at)?) / 16384.0) };
                let (mut a, mut b, mut c2, mut dd) = (1.0, 0.0, 0.0, 1.0);
                if flags & 8 != 0 {
                    a = f2(p)?;
                    dd = a;
                    p += 2;
                } else if flags & 0x40 != 0 {
                    a = f2(p)?;
                    dd = f2(p + 2)?;
                    p += 4;
                } else if flags & 0x80 != 0 {
                    a = f2(p)?;
                    b = f2(p + 2)?;
                    c2 = f2(p + 4)?;
                    dd = f2(p + 6)?;
                    p += 8;
                }
                let t = transform;
                let combined = [
                    t[0] * a + t[2] * b,
                    t[1] * a + t[3] * b,
                    t[0] * c2 + t[2] * dd,
                    t[1] * c2 + t[3] * dd,
                    t[0] * dx + t[2] * dy + t[4],
                    t[1] * dx + t[3] * dy + t[5],
                ];
                self.outline(sub, depth + 1, out, combined)?;
                if flags & 0x20 == 0 {
                    break;
                }
            }
        }
        Some(())
    }

    /// Render a glyph at `px` pixels per em (with a sub-pixel x offset).
    pub fn render(&self, glyph: u16, px: f32, x_offset: f32) -> Bitmap {
        let mut contours = Vec::new();
        if self.outline(glyph, 0, &mut contours, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]).is_none() || contours.is_empty() {
            return Bitmap::default();
        }
        let s = self.scale(px);
        // To pixels, y down; then the bounding box.
        let mut lines: Vec<(f32, f32, f32, f32)> = Vec::new();
        for c in &contours {
            let pts: Vec<(f32, f32, bool)> = c.iter().map(|(x, y, on)| (x * s + x_offset, -y * s, *on)).collect();
            flatten(&pts, &mut lines);
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (ax, ay, bx, by) in &lines {
            x0 = x0.min(*ax).min(*bx);
            y0 = y0.min(*ay).min(*by);
            x1 = x1.max(*ax).max(*bx);
            y1 = y1.max(*ay).max(*by);
        }
        if !(x0.is_finite() && y0.is_finite() && x1 > x0 && y1 > y0) || x1 - x0 > 2048.0 || y1 - y0 > 2048.0 {
            return Bitmap::default();
        }
        let (left, top) = (x0.floor(), y0.floor());
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "bounded to 2048 just above")]
        let (w, h) = ((x1.ceil() - left) as usize + 1, (y1.ceil() - top) as usize + 1);
        let mut acc = vec![0f32; w * h + 1];
        for (ax, ay, bx, by) in lines {
            draw_line(&mut acc, w, h, ax - left, ay - top, bx - left, by - top);
        }
        let mut alpha = Vec::with_capacity(w * h);
        let mut sum = 0.0f32;
        for v in acc.iter().take(w * h) {
            sum += v;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255")]
            alpha.push((sum.abs().min(1.0) * 255.0) as u8);
        }
        #[allow(clippy::cast_possible_truncation, reason = "bounded to 2048 above")]
        Bitmap { width: w, height: h, left: left as i32, top: -(top as i32), alpha }
    }
}

/// Contour points (on/off curve) to line segments, flattening quadratic curves.
fn flatten(pts: &[(f32, f32, bool)], lines: &mut Vec<(f32, f32, f32, f32)>) {
    let n = pts.len();
    if n < 2 {
        return;
    }
    // Start at an on-curve point (or the midpoint of two off-curve ones).
    let first_on = pts.iter().position(|p| p.2);
    let start = match first_on {
        Some(i) => (pts[i].0, pts[i].1),
        None => ((pts[0].0 + pts[1].0) / 2.0, (pts[0].1 + pts[1].1) / 2.0),
    };
    let offset = first_on.unwrap_or(0);
    let mut cur = start;
    let mut control: Option<(f32, f32)> = None;
    let quad = |from: (f32, f32), c: (f32, f32), to: (f32, f32), lines: &mut Vec<(f32, f32, f32, f32)>| {
        let dev = ((from.0 - 2.0 * c.0 + to.0).powi(2) + (from.1 - 2.0 * c.1 + to.1).powi(2)).sqrt();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 1..=16")]
        let steps = (dev.sqrt() * 1.5).clamp(1.0, 16.0) as u32;
        let mut prev = from;
        for i in 1..=steps {
            #[allow(clippy::cast_precision_loss, reason = "at most 16")]
            let t = i as f32 / steps as f32;
            let mt = 1.0 - t;
            let p = (mt * mt * from.0 + 2.0 * mt * t * c.0 + t * t * to.0, mt * mt * from.1 + 2.0 * mt * t * c.1 + t * t * to.1);
            lines.push((prev.0, prev.1, p.0, p.1));
            prev = p;
        }
    };
    for k in 1..=n {
        let p = pts[(offset + k) % n];
        let pt = (p.0, p.1);
        match (p.2, control) {
            (true, None) => {
                lines.push((cur.0, cur.1, pt.0, pt.1));
                cur = pt;
            }
            (true, Some(c)) => {
                quad(cur, c, pt, lines);
                cur = pt;
                control = None;
            }
            (false, None) => control = Some(pt),
            (false, Some(c)) => {
                let mid = ((c.0 + pt.0) / 2.0, (c.1 + pt.1) / 2.0);
                quad(cur, c, mid, lines);
                cur = mid;
                control = Some(pt);
            }
        }
    }
    match control {
        Some(c) => quad(cur, c, start, lines),
        None => lines.push((cur.0, cur.1, start.0, start.1)),
    }
}

/// Signed-area accumulation of one line (the font-rs approach): after a
/// running sum along each row, the buffer holds exact coverage.
fn draw_line(acc: &mut [f32], w: usize, h: usize, x0: f32, y0: f32, x1: f32, y1: f32) {
    if (y0 - y1).abs() < f32::EPSILON {
        return;
    }
    let (dir, x0, y0, x1, y1) = if y0 < y1 { (1.0, x0, y0, x1, y1) } else { (-1.0, x1, y1, x0, y0) };
    let dxdy = (x1 - x0) / (y1 - y0);
    let mut x = x0;
    let y_start = y0.max(0.0);
    if y0 < 0.0 {
        x -= y0 * dxdy;
    }
    #[allow(clippy::cast_precision_loss, reason = "glyph bitmaps are at most 2049 rows")]
    let y_end = y1.min(h as f32);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "both clamped to the bitmap")]
    let (ys, ye) = (y_start as usize, y_end.ceil() as usize);
    for y in ys..ye.min(h) {
        #[allow(clippy::cast_precision_loss, reason = "small row index")]
        let yf = y as f32;
        let dy = (yf + 1.0).min(y_end) - yf.max(y_start);
        let xnext = x + dxdy * dy;
        let d = dy * dir;
        let (xa, xb) = if x < xnext { (x, xnext) } else { (xnext, x) };
        let xa = xa.max(0.0);
        let row = y * w;
        #[allow(clippy::cast_precision_loss, reason = "small column index")]
        let wf = w as f32;
        let xb = xb.min(wf - 1.0);
        let x0i = xa.floor();
        let x1i = xb.ceil();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to the bitmap")]
        let (x0u, x1u) = (x0i as usize, x1i as usize);
        let mut add = |i: usize, v: f32| {
            if let Some(a) = acc.get_mut(row + i) {
                *a += v;
            }
        };
        if x1u <= x0u + 1 {
            let xmf = 0.5 * (x + xnext) - x0i;
            add(x0u, d - d * xmf);
            add(x0u + 1, d * xmf);
        } else {
            let s = (x1i - x0i).recip();
            let x0f = xa - x0i;
            let a0 = 0.5 * s * (1.0 - x0f) * (1.0 - x0f);
            let x1f = xb - x1i + 1.0;
            let am = 0.5 * s * x1f * x1f;
            add(x0u, d * a0);
            if x1u == x0u + 2 {
                add(x0u + 1, d * (1.0 - a0 - am));
            } else {
                let a1 = s * (1.5 - x0f);
                add(x0u + 1, d * (a1 - a0));
                for xi in x0u + 2..x1u - 1 {
                    add(xi, d * s);
                }
                let a2 = a1 + (x1u - x0u - 3) as f32 * s;
                add(x1u - 1, d * (1.0 - a2 - am));
            }
            add(x1u, d * am);
        }
        x = xnext;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEJAVU: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../build/seed/root/usr/share/fonts/dejavu/DejaVuSansMono.ttf");

    #[test]
    fn garbage_is_refused_not_a_crash() {
        assert!(Font::parse(vec![]).is_none());
        assert!(Font::parse(vec![0xff; 4096]).is_none());
        let mut fake = vec![0u8; 64];
        fake[5] = 1; // one table, pointing nowhere
        assert!(Font::parse(fake).is_none());
    }

    #[test]
    fn dejavu_renders_letters() {
        let Ok(font) = Font::load(DEJAVU) else { return }; // only where the seed is built
        let g = font.glyph_index('A');
        assert_ne!(g, 0);
        let b = font.render(g, 32.0, 0.0);
        assert!(b.width > 10 && b.height > 15, "{}x{}", b.width, b.height);
        let ink: u32 = b.alpha.iter().map(|a| u32::from(*a)).sum();
        assert!(ink > 255 * 40, "the glyph has ink");
        assert_eq!(font.render(font.glyph_index(' '), 32.0, 0.0).width, 0);
        assert!(font.advance(g, 20.0) > 10.0);
        // Box drawing and a CJK-less fallback both resolve without panicking.
        let _ = font.render(font.glyph_index('─'), 16.0, 0.0);
        let _ = font.render(font.glyph_index('漢'), 16.0, 0.0);
    }
}
