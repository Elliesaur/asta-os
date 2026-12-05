//! Talking on every console at once: the boot chat writes to all of Asta's
//! terminal lines (the screen, serial lines, a virtio console) and reads a
//! line from whichever one the person types into. So the chat continues where they
//! were looking when they typed in AstaBoot's menu.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsFd;

struct Term {
    r: File,
    w: File,
}

pub struct Consoles {
    terms: Vec<Term>,
}

impl Consoles {
    /// The given terminals (those that open); stdin/stdout if none do.
    pub fn open(paths: &[String]) -> Consoles {
        let mut terms = Vec::new();
        for p in paths {
            if let Ok(f) = OpenOptions::new().read(true).write(true).open(p) {
                if let Ok(w) = f.try_clone() {
                    terms.push(Term { r: f, w });
                }
            }
        }
        if terms.is_empty() {
            return Consoles::stdio();
        }
        Consoles { terms }
    }

    /// Just this process's stdin and stdout.
    pub fn stdio() -> Consoles {
        let r = std::io::stdin().as_fd().try_clone_to_owned().map(File::from);
        let w = std::io::stdout().as_fd().try_clone_to_owned().map(File::from);
        match (r, w) {
            (Ok(r), Ok(w)) => Consoles { terms: vec![Term { r, w }] },
            _ => Consoles { terms: Vec::new() },
        }
    }

    /// Write to every console (CRLF only where a terminal doesn't add the CR).
    pub fn say(&mut self, text: &str) {
        for t in &mut self.terms {
            let text = asta_sys::terminal_text(t.w.as_fd(), text);
            let _ = t.w.write_all(text.as_bytes());
            let _ = t.w.flush();
        }
    }

    /// A line typed on any console, or None after `secs` with no input.
    pub fn read_line(&mut self, secs: u64) -> Option<String> {
        let ms = i32::try_from(secs.saturating_mul(1000)).unwrap_or(i32::MAX);
        let mut fds: Vec<asta_sys::PollFd> = self.terms.iter().map(|t| asta_sys::PollFd::new(t.r.as_fd(), asta_sys::POLLIN)).collect();
        match asta_sys::poll(&mut fds, ms) {
            Ok(n) if n > 0 => {}
            _ => return None,
        }
        let ready = fds.iter().position(|f| f.revents & asta_sys::POLLIN != 0)?;
        let t = self.terms.get_mut(ready)?;
        // Terminals in canonical mode hand over a whole line per read.
        let mut buf = [0u8; 1024];
        let n = t.r.read(&mut buf).ok().filter(|n| *n > 0)?;
        let line = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).trim().to_string();
        Some(line)
    }

    /// Turn echo off (for typing a key) or back on, on every console.
    pub fn echo(&mut self, on: bool) {
        for t in &self.terms {
            if let Ok(mut tio) = asta_sys::termios(t.r.as_fd()) {
                if on {
                    tio.lflag |= asta_sys::ECHO;
                } else {
                    tio.lflag &= !asta_sys::ECHO;
                }
                let _ = asta_sys::set_termios(t.r.as_fd(), &tio);
            }
        }
    }
}
