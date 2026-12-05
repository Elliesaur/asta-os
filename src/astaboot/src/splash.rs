//! The boot picture: Asta's name on a dark screen, with a bar that moves
//! while AstaBoot waits for a key.
//!
//! The picture is docs/astaos-boot.svg, turned into coverage masks by
//! host/splash.py when AstaBoot is built (see there for the format). This
//! only reads that data, checking every length, and paints it. A machine
//! with no screen, or a picture that doesn't parse or fit, shows nothing:
//! the boot menu works the same without it.

use crate::uefi::Screen;
use alloc::vec::Vec;

static PICTURE: &[u8] = include_bytes!("splash.bin");

/// Where the picture sits: a little below the middle, leaving the top of the
/// screen to AstaBoot's text.
const CENTRE_Y_PERCENT: usize = 58;
/// How long the bar takes to cross its track once.
const SWEEP_MS: u64 = 1600;

pub struct Splash {
    screen: Screen,
    background: u32,
    /// The track's left edge, top edge, width and height on this screen.
    track: (usize, usize, usize, usize),
    track_colour: u32,
    bar_colour: u32,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes(&mut self, n: usize) -> Option<&[u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1)?.first().copied()
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn i16(&mut self) -> Option<i16> {
        Some(i16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn colour(&mut self) -> Option<u32> {
        let c = self.bytes(3)?;
        Some(rgb(*c.first()?, *c.get(1)?, *c.get(2)?))
    }
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// `over` on `under`, `alpha` of 255 parts.
fn blend(under: u32, over: u32, alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let channel = |shift: u32| {
        let (u, o) = ((under >> shift) & 0xff, (over >> shift) & 0xff);
        (u.saturating_mul(255u32.saturating_sub(a)).saturating_add(o.saturating_mul(a)) / 255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

/// A position given from the screen's centre, as a screen coordinate.
fn place(centre: usize, offset: i16) -> Option<usize> {
    let offset = isize::from(offset);
    isize::try_from(centre).ok()?.checked_add(offset).and_then(|v| usize::try_from(v).ok())
}

/// Paint the picture on `screen`. None when there's nothing to show.
pub fn show(screen: Screen) -> Option<Splash> {
    let mut r = Reader(PICTURE);
    if r.bytes(4)? != b"ASPL" || r.u8()? != 1 {
        return None;
    }
    let layers = r.u8()?;
    // The picture's own background is a very dark blue. The firmware draws
    // its text on black cells, which would show as boxes on it, so the whole
    // screen is black instead.
    let _pictures_background = r.colour()?;
    let background = 0;
    let (cx, cy) = (screen.width / 2, screen.height.saturating_mul(CENTRE_Y_PERCENT) / 100);
    screen.fill(0, 0, screen.width, screen.height, background);
    for _ in 0..layers {
        let (x, y) = (r.i16()?, r.i16()?);
        let (w, h) = (usize::from(r.u16()?), usize::from(r.u16()?));
        let colour = r.colour()?;
        let cover = r.bytes(w.checked_mul(h)?)?;
        let mut pixels: Vec<u32> = cover.iter().map(|a| blend(background, colour, *a)).collect();
        // A picture wider than the screen is left out, never cut off.
        if let (Some(px), Some(py)) = (place(cx, x), place(cy, y)) {
            screen.draw(&mut pixels, px, py, w, h);
        }
    }
    let (tx, ty) = (place(cx, r.i16()?)?, place(cy, r.i16()?)?);
    let track = (tx, ty, usize::from(r.u16()?), usize::from(r.u16()?));
    let bar_colour = r.colour()?;
    let splash = Splash { screen, background, track, track_colour: blend(background, rgb(0xf4, 0xf1, 0xea), 30), bar_colour };
    splash.tick(0);
    Some(splash)
}

impl Splash {
    /// Draw the bar where it is `ms` milliseconds in: it slides across the
    /// track, a third of its width, and comes round again.
    pub fn tick(&self, ms: u64) {
        let (x, y, w, h) = self.track;
        let bar = w / 3;
        if bar == 0 {
            return;
        }
        // From just off the left end to just off the right end.
        let span = u64::try_from(w.saturating_add(bar)).unwrap_or(u64::MAX);
        let along = usize::try_from((ms % SWEEP_MS).saturating_mul(span) / SWEEP_MS).unwrap_or(usize::MAX);
        let start = along.saturating_sub(bar).min(w);
        let end = along.min(w);
        self.screen.fill(x, y, w, h, self.track_colour);
        self.screen.fill(x.saturating_add(start), y, end.saturating_sub(start), h, self.bar_colour);
    }

    /// The picture's background colour: for whoever wants to clear the screen to it.
    #[allow(dead_code, reason = "kept for callers that repaint")]
    pub fn background(&self) -> u32 {
        self.background
    }
}
