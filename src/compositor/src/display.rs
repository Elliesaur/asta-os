//! The screen: a connected output driven by KMS, a dumb buffer it scans out,
//! and a shadow canvas we draw into (reading back from device memory is slow).

use asta_sys::drm::{self, ClipRect, DumbBuffer, ModeInfo};
use std::fs::File;
use std::os::fd::AsFd;

pub struct Display {
    card: File,
    buffer: DumbBuffer,
    fb: u32,
    crtc: u32,
    connector: u32,
    mode: ModeInfo,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

impl Display {
    /// The first DRM device with a connected display: card0 is usually it,
    /// but with the firmware's framebuffer (simpledrm) handed over to the
    /// real driver at boot, the screen can be card1.
    pub fn open_first() -> Result<Display, String> {
        let mut first_err = None;
        for i in 0..8 {
            let path = format!("/dev/dri/card{}", i);
            if std::fs::metadata(&path).is_err() {
                continue;
            }
            match Display::open(&path) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_else(|| "no display device (/dev/dri/card*)".into()))
    }

    pub fn open(path: &str) -> Result<Display, String> {
        let card = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{}: {}", path, e))?;
        let res = drm::resources(card.as_fd()).map_err(|e| format!("resources: {}", e))?;
        let mut chosen = None;
        for id in &res.connectors {
            let c = drm::connector(card.as_fd(), *id).map_err(|e| format!("connector {}: {}", id, e))?;
            if c.connected && !c.modes.is_empty() {
                chosen = Some(c);
                break;
            }
        }
        let conn = chosen.ok_or("no connected display")?;
        let mode: ModeInfo = conn
            .modes
            .iter()
            .find(|m| m.kind & drm::MODE_TYPE_PREFERRED != 0)
            .or_else(|| conn.modes.first())
            .copied()
            .ok_or("the display has no modes")?;
        // A CRTC this connector's encoder can drive.
        let mut crtc = None;
        for enc in std::iter::once(conn.encoder_id).chain(conn.encoders.iter().copied()).filter(|e| *e != 0) {
            let (current, possible) = drm::encoder_crtcs(card.as_fd(), enc).map_err(|e| format!("encoder: {}", e))?;
            if current != 0 {
                crtc = Some(current);
                break;
            }
            crtc = res.crtcs.iter().enumerate().find(|(i, _)| u32::try_from(*i).ok().and_then(|i| 1u32.checked_shl(i)).is_some_and(|bit| possible & bit != 0)).map(|(_, c)| *c);
            if crtc.is_some() {
                break;
            }
        }
        let crtc = crtc.ok_or("no CRTC for the display")?;
        let (width, height) = (u32::from(mode.hdisplay), u32::from(mode.vdisplay));
        let buffer = drm::create_dumb(card.as_fd(), width, height).map_err(|e| format!("buffer: {}", e))?;
        let fb = drm::add_framebuffer(card.as_fd(), &buffer).map_err(|e| format!("framebuffer: {}", e))?;
        drm::set_crtc(card.as_fd(), crtc, fb, conn.id, mode).map_err(|e| format!("mode setting: {}", e))?;
        Ok(Display { card, buffer, fb, crtc, connector: conn.id, mode, width, height, refresh: mode.vrefresh.max(1) })
    }

    /// Give up the display (switching to another terminal): the kernel's
    /// text console, or another program, may draw now.
    pub fn release(&self) {
        if let Err(e) = asta_sys::drm_master(self.card.as_fd(), false) {
            eprintln!("asta-compositor: dropping the display: {}", e);
        }
    }

    /// Take the display back and show our buffer again (the caller redraws).
    pub fn reclaim(&self) -> Result<(), String> {
        asta_sys::drm_master(self.card.as_fd(), true).map_err(|e| format!("taking the display back: {}", e))?;
        drm::set_crtc(self.card.as_fd(), self.crtc, self.fb, self.connector, self.mode).map_err(|e| format!("mode setting: {}", e))
    }

    /// Copy the changed rectangle of `canvas` (width*height XRGB pixels) to the screen.
    pub fn present(&mut self, canvas: &[u32], damage: Rect) -> Result<(), String> {
        let r = damage.clip(self.width, self.height);
        if r.w == 0 || r.h == 0 {
            return Ok(());
        }
        let (w, pitch) = (usize::try_from(self.width).unwrap_or(0), usize::try_from(self.buffer.pitch).unwrap_or(0));
        let pixels = self.buffer.pixels();
        for y in r.y..r.y.saturating_add(r.h) {
            let (y, x0, x1) = (usize::try_from(y).unwrap_or(0), usize::try_from(r.x).unwrap_or(0), usize::try_from(r.x.saturating_add(r.w)).unwrap_or(0));
            let src = canvas.get(y.saturating_mul(w).saturating_add(x0)..y.saturating_mul(w).saturating_add(x1)).unwrap_or(&[]);
            let start = y.saturating_mul(pitch).saturating_add(x0.saturating_mul(4));
            if let Some(dst) = pixels.get_mut(start..start.saturating_add(src.len().saturating_mul(4))) {
                for (d, s) in dst.chunks_exact_mut(4).zip(src) {
                    d.copy_from_slice(&s.to_le_bytes());
                }
            }
        }
        let clip = ClipRect {
            x1: u16::try_from(r.x).unwrap_or(0),
            y1: u16::try_from(r.y).unwrap_or(0),
            x2: u16::try_from(r.x.saturating_add(r.w)).unwrap_or(u16::MAX),
            y2: u16::try_from(r.y.saturating_add(r.h)).unwrap_or(u16::MAX),
        };
        drm::dirty(self.card.as_fd(), self.fb, &[clip]).map_err(|e| format!("dirty: {}", e))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        // Negative origins are clipped to 0 (and the size shrinks with them).
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = (x.saturating_add(w).max(x0), y.saturating_add(h).max(y0));
        Rect { x: x0.unsigned_abs(), y: y0.unsigned_abs(), w: x1.saturating_sub(x0).unsigned_abs(), h: y1.saturating_sub(y0).unsigned_abs() }
    }

    pub fn empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub fn union(&self, o: Rect) -> Rect {
        if self.empty() {
            return o;
        }
        if o.empty() {
            return *self;
        }
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let x1 = self.x.saturating_add(self.w).max(o.x.saturating_add(o.w));
        let y1 = self.y.saturating_add(self.h).max(o.y.saturating_add(o.h));
        Rect { x: x0, y: y0, w: x1.saturating_sub(x0), h: y1.saturating_sub(y0) }
    }

    pub fn clip(&self, width: u32, height: u32) -> Rect {
        let x = self.x.min(width);
        let y = self.y.min(height);
        Rect { x, y, w: self.w.min(width.saturating_sub(x)), h: self.h.min(height.saturating_sub(y)) }
    }
}
