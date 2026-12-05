//! A small line editor for the interactive CLI: typing, backspace, Ctrl-U,
//! Ctrl-C, Ctrl-D, Ctrl-Z (end), Tab (complete), ? (help), and up/down for
//! history. Runs the terminal in raw mode and always restores it.

use asta_sys::Termios;
use std::io::{Read, Write};
use std::os::fd::AsFd;

pub enum Input {
    Line(String),
    Interrupt,
    Eof,
}

const MAX_LINE: usize = 512;

pub struct Editor {
    saved: Termios,
    history: Vec<String>,
}

impl Editor {
    /// None when stdin isn't a terminal (then lines are read plainly).
    pub fn new() -> Option<Editor> {
        let stdin = std::io::stdin();
        let saved = asta_sys::termios(stdin.as_fd()).ok()?;
        let mut raw = saved;
        raw.lflag &= !(asta_sys::ICANON | asta_sys::ECHO);
        raw.iflag &= !asta_sys::ICRNL;
        if let Some(c) = raw.cc.get_mut(asta_sys::VMIN) {
            *c = 1;
        }
        if let Some(c) = raw.cc.get_mut(asta_sys::VTIME) {
            *c = 0;
        }
        asta_sys::set_termios(stdin.as_fd(), &raw).ok()?;
        Some(Editor { saved, history: Vec::new() })
    }

    pub fn read(&mut self, prompt: &str, complete: impl Fn(&str) -> Option<String>, help: impl Fn(&str) -> Vec<(String, String)>) -> Input {
        let mut out = std::io::stdout();
        let mut line = String::new();
        let mut hist = self.history.len();
        let redraw = |out: &mut std::io::Stdout, line: &str| {
            let _ = write!(out, "\r\x1b[K{}{}", prompt, line);
            let _ = out.flush();
        };
        redraw(&mut out, &line);
        let mut stdin = std::io::stdin().lock();
        let mut byte = [0u8; 1];
        let mut pending: Vec<u8> = Vec::new(); // UTF-8 sequence being assembled
        loop {
            match stdin.read(&mut byte) {
                Ok(1) => {}
                _ => return Input::Eof,
            }
            let b = byte.first().copied().unwrap_or(0);
            match b {
                b'\r' | b'\n' => {
                    let _ = write!(out, "\r\n");
                    if !line.trim().is_empty() && self.history.last() != Some(&line) {
                        self.history.push(line.clone());
                        if self.history.len() > 100 {
                            self.history.remove(0);
                        }
                    }
                    return Input::Line(line);
                }
                0x03 => {
                    let _ = write!(out, "^C\r\n");
                    return Input::Interrupt;
                }
                0x04 if line.is_empty() => {
                    let _ = write!(out, "\r\n");
                    return Input::Eof;
                }
                0x1a => {
                    let _ = write!(out, "^Z\r\n");
                    return Input::Line("end".into());
                }
                0x15 => line.clear(),
                0x7f | 0x08 => {
                    line.pop();
                }
                b'\t' => {
                    if let Some(c) = complete(&line) {
                        line = c;
                    }
                }
                b'?' => {
                    let _ = write!(out, "?\r\n");
                    let options = help(&line);
                    if options.is_empty() {
                        let _ = write!(out, "% Unrecognized command\r\n");
                    }
                    for (k, h) in options {
                        let _ = write!(out, "  {:<18} {}\r\n", k, h);
                    }
                }
                0x1b => {
                    // Arrow keys: ESC [ A (up) / ESC [ B (down); others ignored.
                    let mut seq = [0u8; 2];
                    if stdin.read_exact(&mut seq).is_err() {
                        return Input::Eof;
                    }
                    match seq {
                        [b'[', b'A'] if hist > 0 => {
                            hist = hist.saturating_sub(1);
                            line = self.history.get(hist).cloned().unwrap_or_default();
                        }
                        [b'[', b'B'] => {
                            hist = hist.saturating_add(1).min(self.history.len());
                            line = self.history.get(hist).cloned().unwrap_or_default();
                        }
                        _ => {}
                    }
                }
                0x20..=0x7e if line.len() < MAX_LINE => line.push(char::from(b)),
                0x80..=0xff if line.len() < MAX_LINE => {
                    pending.push(b);
                    if let Ok(s) = std::str::from_utf8(&pending) {
                        line.push_str(s);
                        pending.clear();
                    } else if pending.len() >= 4 {
                        pending.clear();
                    }
                }
                _ => {}
            }
            redraw(&mut out, &line);
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = asta_sys::set_termios(std::io::stdin().as_fd(), &self.saved);
    }
}
