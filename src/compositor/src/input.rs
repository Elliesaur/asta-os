//! Keyboards, mice and tablets, read straight from evdev.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;

pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_TOUCH: u16 = 0x14a;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_WHEEL: u16 = 8;

pub enum Event {
    /// Absolute position as a fraction of the screen (tablets).
    Absolute { x: Option<f64>, y: Option<f64> },
    Relative { dx: i32, dy: i32 },
    Wheel(i32),
    Button { code: u16, pressed: bool },
    Key { code: u16, pressed: bool },
}

pub struct Device {
    pub file: File,
    ranges: [(i32, i32); 2],
}

/// All input devices (event0, event1, ...), opened non-blocking.
pub fn open_all() -> Vec<Device> {
    let mut out = Vec::new();
    for i in 0..32 {
        let path = format!("/dev/input/event{}", i);
        let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(0o4000).open(&path) else { continue }; // O_NONBLOCK
        let range = |axis| asta_sys::drm::abs_info(file.as_fd(), axis).map(|a| (a.minimum, a.maximum)).unwrap_or((0, 0));
        let ranges = [range(0), range(1)];
        out.push(Device { file, ranges });
    }
    out
}

use std::os::unix::fs::OpenOptionsExt;

impl Device {
    /// Every event that's waiting.
    pub fn read(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        let mut buf = [0u8; 24 * 64];
        let Ok(n) = self.file.read(&mut buf) else { return events };
        for ev in buf.get(..n).unwrap_or(&[]).chunks_exact(24) {
            let kind = u16::from_ne_bytes([ev.get(16).copied().unwrap_or(0), ev.get(17).copied().unwrap_or(0)]);
            let code = u16::from_ne_bytes([ev.get(18).copied().unwrap_or(0), ev.get(19).copied().unwrap_or(0)]);
            let value = i32::from_ne_bytes([ev.get(20).copied().unwrap_or(0), ev.get(21).copied().unwrap_or(0), ev.get(22).copied().unwrap_or(0), ev.get(23).copied().unwrap_or(0)]);
            match kind {
                EV_REL if code == REL_X => events.push(Event::Relative { dx: value, dy: 0 }),
                EV_REL if code == REL_Y => events.push(Event::Relative { dx: 0, dy: value }),
                EV_REL if code == REL_WHEEL => events.push(Event::Wheel(value)),
                EV_ABS if code < 2 => {
                    let (lo, hi) = self.ranges.get(usize::from(code)).copied().unwrap_or((0, 0));
                    if hi > lo {
                        let f = f64::from(value.saturating_sub(lo)) / f64::from(hi.saturating_sub(lo));
                        events.push(if code == 0 { Event::Absolute { x: Some(f), y: None } } else { Event::Absolute { x: None, y: Some(f) } });
                    }
                }
                // value 2 is auto-repeat: clients repeat keys themselves.
                EV_KEY if value == 2 => {}
                EV_KEY if (BTN_LEFT..=BTN_MIDDLE).contains(&code) || code == BTN_TOUCH => {
                    let code = if code == BTN_TOUCH { BTN_LEFT } else { code };
                    events.push(Event::Button { code, pressed: value == 1 });
                }
                EV_KEY if code < 0x100 => events.push(Event::Key { code, pressed: value == 1 }),
                _ => {}
            }
        }
        events
    }
}
