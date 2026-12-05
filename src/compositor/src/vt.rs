//! The compositor's own virtual terminal, as on any Linux desktop: it takes
//! a free VT (tty7 when tty1-6 have sessions), shows it, puts it in graphics
//! mode with its keyboard off (the compositor reads evdev; without K_OFF the
//! same keys would also reach a terminal behind it), and switches on
//! Ctrl+Alt+F1..F12. Leaving, it gives up the display (DRM master) first so
//! the kernel's text console can draw; coming back (Alt+F7 or whichever VT
//! it is, from a text terminal), it takes the display again and redraws.
//!
//! Every step is best effort: without virtual terminals (no /dev/tty0) the
//! compositor just runs, as it did before.

use asta_sys::{K_OFF, K_UNICODE, KD_GRAPHICS, KD_TEXT};
use std::fs::{File, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;

const O_NOCTTY: i32 = 0o400;

pub struct Vt {
    /// /dev/tty0, for queries and switching.
    tty0: File,
    /// Our terminal, kept open so nobody else takes it.
    ours: File,
    pub number: u16,
    /// The terminal shown before we took over, shown again when we exit.
    previous: u16,
}

impl Vt {
    /// Take a free terminal and show it. None if there are no VTs.
    pub fn take() -> Option<Vt> {
        let open = |p: &str| OpenOptions::new().read(true).write(true).custom_flags(O_NOCTTY).open(p);
        let tty0 = open("/dev/tty0").ok()?;
        let previous = asta_sys::vt_active(tty0.as_fd()).ok()?;
        let number = asta_sys::vt_free(tty0.as_fd()).ok()?;
        let ours = open(&format!("/dev/tty{}", number)).ok()?;
        match asta_sys::vt_switch(tty0.as_fd(), number) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("asta-compositor: tty{} wasn't shown (another program holds the screen?)", number);
                return None;
            }
            Err(e) => {
                eprintln!("asta-compositor: can't switch to tty{}: {}", number, e);
                return None;
            }
        }
        let vt = Vt { tty0, ours, number, previous };
        vt.claim();
        eprintln!("asta-compositor: on tty{} (Ctrl+Alt+F1..F6 for the text terminals)", number);
        Some(vt)
    }

    /// Graphics mode, keyboard off: the terminal stays out of our way.
    /// Again each time our terminal is shown (leaving sets text mode).
    pub fn claim(&self) {
        if let Err(e) = asta_sys::kd_set_mode(self.ours.as_fd(), KD_GRAPHICS) {
            eprintln!("asta-compositor: KD_GRAPHICS: {}", e);
        }
        if let Err(e) = asta_sys::kd_set_keyboard(self.ours.as_fd(), K_OFF) {
            eprintln!("asta-compositor: K_OFF: {}", e);
        }
    }

    /// Whether our terminal is the one shown.
    pub fn shown(&self) -> bool {
        asta_sys::vt_active(self.tty0.as_fd()).map(|n| n == self.number).unwrap_or(true)
    }

    /// Show terminal `n` (the caller has given up the display first). Our
    /// terminal goes to text mode first: the kernel ignores switches away
    /// from a graphics-mode terminal unless its owner handles them with
    /// signals (VT_PROCESS), which we don't. The keyboard stays off.
    pub fn switch_to(&self, n: u16) {
        if n == self.number {
            return;
        }
        let _ = asta_sys::kd_set_mode(self.ours.as_fd(), KD_TEXT);
        match asta_sys::vt_switch(self.tty0.as_fd(), n) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("asta-compositor: tty{} wasn't shown", n);
                self.claim();
            }
            Err(e) => {
                eprintln!("asta-compositor: can't switch to tty{}: {}", n, e);
                self.claim();
            }
        }
    }
}

impl Drop for Vt {
    /// Back to text, keyboard on, and the terminal that was shown before.
    fn drop(&mut self) {
        let _ = asta_sys::kd_set_mode(self.ours.as_fd(), KD_TEXT);
        let _ = asta_sys::kd_set_keyboard(self.ours.as_fd(), K_UNICODE);
        if self.shown() {
            let back = if self.previous == self.number || self.previous == 0 { 1 } else { self.previous };
            let _ = asta_sys::vt_switch(self.tty0.as_fd(), back);
        }
    }
}

/// Linux key codes for the switch combination.
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_RIGHTALT: u16 = 100;

/// F1..F12 as a terminal number.
pub fn function_key(code: u16) -> Option<u16> {
    match code {
        59..=68 => Some(code.saturating_sub(58)), // F1..F10
        87 => Some(11),
        88 => Some(12),
        _ => None,
    }
}
