//! asta-term: a terminal for Asta's GUI.
//!
//!   asta-term                 a login shell (bash -l)
//!   asta-term -- PROGRAM ARGS run something else, e.g. asta-term -- claude
//!
//! The mouse wheel and Shift+PageUp/PageDown scroll back, and the view stays
//! where it is while the program keeps writing; typing returns to the
//! bottom. A program that asked for mouse reports gets the wheel instead,
//! and a full-screen one without them gets arrow keys. Drag to select text (it's copied when you let
//! go); Ctrl+Shift+C copies the selection, Ctrl+Shift+V pastes (bracketed
//! when the program asks for that). The clipboard is shared with the host
//! when the VM has a SPICE agent channel. Everything else goes to the program.

#![forbid(unsafe_code)]

mod vt;

use gui::draw::{mix, Image, Text};
use gui::font::Font;
use gui::keys::{self, Mods};
use gui::window::{Event, Window};
use std::io::{Read, Write};
use std::os::fd::AsFd;
use vt::{Cell, Color, Screen};

/// The size it opens at; after that, whatever size the window is given.
const COLS: usize = 100;
const ROWS: usize = 30;
const SIZE: f32 = 15.0;
const BG: u32 = 0xff1e_2329;
const FG: u32 = 0xffe8_eaed;

fn palette(i: u8) -> u32 {
    const BASE: [u32; 16] = [
        0xff1e_2329, 0xffe0_6c75, 0xff98_c379, 0xffe5_c07b, 0xff61_afef, 0xffc6_78dd, 0xff56_b6c2, 0xffd0_d4da,
        0xff5c_6370, 0xffff_7b86, 0xffb5_e890, 0xffff_d68a, 0xff82_c4ff, 0xffdd_9bf0, 0xff78_d6e2, 0xffff_ffff,
    ];
    match i {
        0..=15 => BASE.get(usize::from(i)).copied().unwrap_or(FG),
        16..=231 => {
            let n = u32::from(i.saturating_sub(16));
            let level = |v: u32| if v == 0 { 0 } else { v.saturating_mul(40).saturating_add(55) };
            0xff00_0000 | (level(n / 36) << 16) | (level((n / 6) % 6) << 8) | level(n % 6)
        }
        _ => {
            let g = u32::from(i.saturating_sub(232)).saturating_mul(10).saturating_add(8);
            0xff00_0000 | (g << 16) | (g << 8) | g
        }
    }
}

fn rgb(c: Color, default: u32) -> u32 {
    match c {
        Color::Default => default,
        Color::Index(i) => palette(i),
        Color::Rgb(r, g, b) => 0xff00_0000 | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
    }
}

const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const BTN_LEFT: u32 = 0x110;

/// A selection, in view coordinates (row, column), from where the drag
/// started to where it is now.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Selection {
    from: (usize, usize),
    to: (usize, usize),
}

impl Selection {
    /// Start and end in reading order.
    fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.from <= self.to {
            (self.from, self.to)
        } else {
            (self.to, self.from)
        }
    }

    fn contains(&self, r: usize, c: usize) -> bool {
        let (a, b) = self.ordered();
        (r, c) >= a && (r, c) <= b
    }
}

/// The row shown at view row `r` (scrollback when scrolled up).
fn view_row(s: &Screen, scroll: usize, r: usize) -> Option<&Vec<Cell>> {
    let back = s.scrollback.len();
    if r < scroll {
        s.scrollback.get(back.saturating_sub(scroll).saturating_add(r))
    } else {
        s.grid.get(r.saturating_sub(scroll))
    }
}

/// The selected text. A row selected to its end that fills the whole width
/// runs on into the next without a newline: long lines the program wrapped
/// (a sign-in link, say) copy as one line.
fn selected_text(s: &Screen, scroll: usize, sel: Selection) -> String {
    let ((r0, c0), (r1, c1)) = sel.ordered();
    let mut out = String::new();
    for r in r0..=r1 {
        let Some(row) = view_row(s, scroll, r) else { continue };
        let from = if r == r0 { c0 } else { 0 };
        let to = if r == r1 { c1.min(row.len().saturating_sub(1)) } else { row.len().saturating_sub(1) };
        let piece: String = row.get(from..=to).unwrap_or(&[]).iter().map(|c| c.ch).collect();
        let trimmed = piece.trim_end();
        out.push_str(trimmed);
        let full = trimmed.len() == piece.len() && to.saturating_add(1) >= row.len();
        if r != r1 && !full {
            out.push('\n');
        }
    }
    out
}

/// What a key sends to the program.
fn key_bytes(code: u32, mods: Mods, app_cursor: bool) -> Vec<u8> {
    let arrow = |c: u8| if app_cursor { vec![0x1b, b'O', c] } else { vec![0x1b, b'[', c] };
    let mut out = match code {
        keys::ENTER | keys::KP_ENTER => vec![b'\r'],
        keys::BACKSPACE => vec![0x7f],
        keys::TAB if mods.shift => b"\x1b[Z".to_vec(),
        keys::TAB => vec![b'\t'],
        keys::ESC => vec![0x1b],
        keys::UP => arrow(b'A'),
        keys::DOWN => arrow(b'B'),
        keys::RIGHT => arrow(b'C'),
        keys::LEFT => arrow(b'D'),
        keys::HOME => b"\x1b[H".to_vec(),
        keys::END => b"\x1b[F".to_vec(),
        keys::PAGE_UP => b"\x1b[5~".to_vec(),
        keys::PAGE_DOWN => b"\x1b[6~".to_vec(),
        keys::INSERT => b"\x1b[2~".to_vec(),
        keys::DELETE => b"\x1b[3~".to_vec(),
        _ => match keys::char_for(code, mods.shift) {
            Some(c) if mods.ctrl && c.is_ascii_alphabetic() => vec![(c.to_ascii_lowercase() as u8) & 0x1f],
            Some('[') if mods.ctrl => vec![0x1b],
            Some(' ') if mods.ctrl => vec![0],
            Some(c) => c.to_string().into_bytes(),
            None => Vec::new(),
        },
    };
    if mods.alt && !out.is_empty() {
        out.insert(0, 0x1b);
    }
    out
}

fn main() {
    if let Err(e) = run() {
        eprintln!("asta-term: {}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let program: Vec<String> = match args.iter().position(|a| a == "--") {
        Some(i) => args.iter().skip(i.saturating_add(1)).cloned().collect(),
        None => vec!["/usr/bin/bash".into(), "-l".into()],
    };
    let first = program.first().ok_or("nothing to run")?;

    let mut text = Text::new(Font::load(gui::MONO)?, SIZE);
    let mut bold = Text::new(Font::load(gui::MONO_BOLD).or_else(|_| Font::load(gui::MONO))?, SIZE);
    let cell_w = text.measure("M").ceil();
    let cell_h = text.line.ceil();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss, reason = "a few hundred pixels")]
    let (cw, ch) = (cell_w as u32, cell_h as u32);
    let (width, height) = (cw.saturating_mul(u32::try_from(COLS).unwrap_or(80)).saturating_add(16), ch.saturating_mul(u32::try_from(ROWS).unwrap_or(24)).saturating_add(16));

    // The pty, and the program on it (in its own session; see `asta run-tty`).
    let (mut master, slave) = asta_sys::open_pty().map_err(|e| format!("pty: {}", e))?;
    let mut cmd = std::process::Command::new("/asta/asta");
    cmd.args(["run-tty", &slave, &COLS.to_string(), &ROWS.to_string(), "--", first]).args(program.iter().skip(1));
    cmd.env("TERM", "xterm-256color").env("COLORTERM", "truecolor").env_remove("WAYLAND_DISPLAY");
    // A terminal an agent opened starts clean: Claude Code marks the programs
    // it runs (CLAUDECODE, CLAUDE_CODE_*), and a Claude Code started in this
    // terminal would otherwise think it's a child session.
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") {
            cmd.env_remove(&key);
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("can't start {}: {}", first, e))?;

    let mut window = Window::open(&format!("Terminal: {}", first.rsplit('/').next().unwrap_or(first)), "asta-term", width, height)?;
    let mut img = Image::new(width, height);
    let mut screen = Screen::new(ROWS, COLS);
    let mut mods = Mods::default();
    let mut scroll = 0usize;
    let mut full = true;
    let mut pointer = (0.0f64, 0.0f64);
    let mut selecting = false;
    let mut selection: Option<Selection> = None;
    let cell_at = |(x, y): (f64, f64), (rows, cols): (usize, usize)| -> (usize, usize) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to the grid")]
        let rc = (((y - 8.0) / f64::from(ch)).max(0.0) as usize, ((x - 8.0) / f64::from(cw)).max(0.0) as usize);
        (rc.0.min(rows.saturating_sub(1)), rc.1.min(cols.saturating_sub(1)))
    };
    let state_path = std::env::var("ASTA_APP_STATE").ok();
    let mut buf = [0u8; 16384];
    loop {
        let mut fds = [asta_sys::PollFd::new(window.fd(), asta_sys::POLLIN), asta_sys::PollFd::new(master.as_fd(), asta_sys::POLLIN)];
        let wait = match window.repeat_timeout() {
            -1 => 500,
            t => t.min(500),
        };
        let _ = asta_sys::poll(&mut fds, wait);
        let [wfd, pfd] = fds;
        if pfd.revents & (asta_sys::POLLIN | asta_sys::POLLHUP) != 0 {
            match master.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let before = screen.pushed;
                    screen.feed(buf.get(..n).unwrap_or(&[]));
                    if scroll != 0 {
                        // Scrolled up: stay on the same text as lines are added below.
                        let added = screen.pushed.wrapping_sub(before);
                        let held = scroll.saturating_add(added);
                        scroll = if screen.on_alt() { 0 } else { held.min(screen.scrollback.len()) };
                        if scroll != held {
                            selection = None; // the oldest lines fell away under it
                        }
                        full = true;
                    }
                    if !screen.replies.is_empty() {
                        let r = std::mem::take(&mut screen.replies);
                        let _ = master.write_all(&r);
                    }
                }
                _ => {
                    // The program ended.
                    let _ = child.wait();
                    return Ok(());
                }
            }
        }
        {
            let mut events = if wfd.revents & asta_sys::POLLIN != 0 { window.dispatch()? } else { Vec::new() };
            events.extend(window.key_repeats());
            for ev in events {
                match ev {
                    Event::Close => {
                        let _ = child.kill();
                        return Ok(());
                    }
                    Event::Key { code, pressed } => {
                        if mods.update(code, pressed) || !pressed {
                            continue;
                        }
                        if mods.ctrl && mods.shift && code == KEY_C {
                            if let Some(sel) = selection {
                                window.copy(&selected_text(&screen, scroll, sel))?;
                            }
                            continue;
                        }
                        if mods.ctrl && mods.shift && code == KEY_V {
                            if let Some(text) = window.paste()? {
                                // Line breaks as Enter would send them; bracketed if asked for.
                                let text = text.replace("\r\n", "\r").replace('\n', "\r");
                                let mut bytes = Vec::new();
                                if screen.bracketed_paste {
                                    bytes.extend_from_slice(b"\x1b[200~");
                                }
                                bytes.extend(text.bytes().filter(|b| *b != 0x1b));
                                if screen.bracketed_paste {
                                    bytes.extend_from_slice(b"\x1b[201~");
                                }
                                master.write_all(&bytes).map_err(|e| e.to_string())?;
                            }
                            continue;
                        }
                        if mods.shift && (code == keys::PAGE_UP || code == keys::PAGE_DOWN) && !screen.on_alt() {
                            let page = screen.rows.saturating_sub(1).max(1);
                            scroll = if code == keys::PAGE_UP { scroll.saturating_add(page).min(screen.scrollback.len()) } else { scroll.saturating_sub(page) };
                            selection = None;
                            full = true;
                            continue;
                        }
                        if selection.take().is_some() {
                            full = true;
                        }
                        let bytes = key_bytes(code, mods, screen.app_cursor);
                        if !bytes.is_empty() {
                            if scroll != 0 {
                                scroll = 0;
                                full = true;
                            }
                            master.write_all(&bytes).map_err(|e| e.to_string())?;
                        }
                    }
                    Event::Scroll(v) if screen.mouse => {
                        // The program reads the mouse: the wheel is its to use.
                        let (row, col) = cell_at(pointer, (screen.rows, screen.cols));
                        let button = if v < 0.0 { 64u8 } else { 65 };
                        let report = if screen.mouse_sgr {
                            format!("\x1b[<{};{};{}M", button, col.saturating_add(1), row.saturating_add(1)).into_bytes()
                        } else {
                            let at = |n: usize| u8::try_from(n.saturating_add(33)).unwrap_or(255);
                            vec![0x1b, b'[', b'M', button.saturating_add(32), at(col), at(row)]
                        };
                        master.write_all(&report).map_err(|e| e.to_string())?;
                    }
                    Event::Scroll(v) if screen.on_alt() => {
                        // A full-screen program has no scrollback here: arrow keys, as xterm sends.
                        let key = key_bytes(if v < 0.0 { keys::UP } else { keys::DOWN }, Mods::default(), screen.app_cursor);
                        master.write_all(&key.repeat(3)).map_err(|e| e.to_string())?;
                    }
                    Event::Scroll(v) => {
                        scroll = if v < 0.0 { scroll.saturating_add(3).min(screen.scrollback.len()) } else { scroll.saturating_sub(3) };
                        selection = None;
                        full = true;
                    }
                    Event::Pointer { x, y } => {
                        pointer = (x, y);
                        if selecting {
                            let to = cell_at(pointer, (screen.rows, screen.cols));
                            if let Some(sel) = selection.as_mut() {
                                if sel.to != to {
                                    sel.to = to;
                                    full = true;
                                }
                            }
                        }
                    }
                    Event::Button { code: BTN_LEFT, pressed: true } => {
                        let at = cell_at(pointer, (screen.rows, screen.cols));
                        selection = Some(Selection { from: at, to: at });
                        selecting = true;
                        full = true;
                    }
                    Event::Button { code: BTN_LEFT, pressed: false } => {
                        selecting = false;
                        match selection {
                            // A click (no drag) clears the selection.
                            Some(sel) if sel.from == sel.to => {
                                selection = None;
                                full = true;
                            }
                            Some(sel) => window.copy(&selected_text(&screen, scroll, sel))?,
                            None => {}
                        }
                    }
                    // The compositor gives the window a size (resizing): as
                    // many cells as fit, the image to match, and the program
                    // told (TIOCSWINSZ on the pty sends it SIGWINCH).
                    Event::Configure { width: w, height: h } if w > 0 && h > 0 => {
                        let (w, h) = (w.clamp(120, 4096), h.clamp(60, 4096));
                        let cols = usize::try_from(w.saturating_sub(16).checked_div(cw).unwrap_or(0)).unwrap_or(COLS).clamp(10, 500);
                        let rows = usize::try_from(h.saturating_sub(16).checked_div(ch).unwrap_or(0)).unwrap_or(ROWS).clamp(3, 300);
                        if (w, h) != (img.w, img.h) {
                            img = Image::new(w, h);
                        }
                        if (rows, cols) != (screen.rows, screen.cols) {
                            screen.resize(rows, cols);
                            selection = None;
                            scroll = 0;
                            let ws = asta_sys::WinSize { rows: u16::try_from(rows).unwrap_or(24), cols: u16::try_from(cols).unwrap_or(80), xpixel: 0, ypixel: 0 };
                            let _ = asta_sys::set_window_size(master.as_fd(), ws);
                        }
                        full = true;
                    }
                    Event::Frame | Event::Configure { .. } | Event::Focus(_) => full = true,
                    _ => {}
                }
            }
        }
        let changed = full || screen.dirty.iter().any(|d| *d);
        if changed && window.configured() && !window.waiting_for_frame() {
            draw(&mut img, &screen, scroll, selection, &mut text, &mut bold, (cw, ch), full);
            screen.dirty.iter_mut().for_each(|d| *d = false);
            full = false;
            window.present(&img)?;
            if let Some(p) = &state_path {
                let _ = std::fs::write(p, screen.text());
            }
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "one drawing pass over everything it needs")]
fn draw(img: &mut Image, s: &Screen, scroll: usize, selection: Option<Selection>, text: &mut Text, bold: &mut Text, (cw, ch): (u32, u32), full: bool) {
    let (cw, ch) = (i32::try_from(cw).unwrap_or(9), i32::try_from(ch).unwrap_or(18));
    if full {
        img.fill(0, 0, i32::try_from(img.w).unwrap_or(0), i32::try_from(img.h).unwrap_or(0), BG);
    }
    // Rows from the scrollback when scrolled up, then the screen.
    let back = s.scrollback.len();
    let row_at = |r: usize| -> Option<&Vec<Cell>> {
        if r < scroll {
            s.scrollback.get(back.saturating_sub(scroll).saturating_add(r))
        } else {
            s.grid.get(r.saturating_sub(scroll))
        }
    };
    #[allow(clippy::cast_possible_truncation, reason = "the ascent is a few pixels")]
    let ascent = text.ascent.round() as i32;
    for r in 0..s.rows {
        if !full && scroll == 0 && !s.dirty.get(r).copied().unwrap_or(false) {
            continue;
        }
        let Some(row) = row_at(r) else { continue };
        let y = i32::try_from(r).unwrap_or(0).saturating_mul(ch).saturating_add(8);
        img.fill(8, y, cw.saturating_mul(i32::try_from(s.cols).unwrap_or(0)), ch, BG);
        for (c, cell) in row.iter().enumerate() {
            let x = i32::try_from(c).unwrap_or(0).saturating_mul(cw).saturating_add(8);
            let (mut fg, mut bg) = (rgb(cell.fg, FG), rgb(cell.bg, BG));
            if cell.bold {
                if let Color::Index(i @ 0..=7) = cell.fg {
                    fg = palette(i.saturating_add(8));
                }
            }
            let at_cursor = scroll == 0 && s.cursor_visible && s.cursor() == (r, c);
            let selected = selection.is_some_and(|sel| sel.contains(r, c));
            if cell.reverse != (at_cursor != selected) {
                std::mem::swap(&mut fg, &mut bg);
                if at_cursor && cell.reverse {
                    bg = mix(bg, FG, 200);
                }
            }
            if bg != BG {
                img.fill(x, y, cw, ch, bg);
            }
            if cell.ch != ' ' {
                let face = if cell.bold { &mut *bold } else { &mut *text };
                #[allow(clippy::cast_precision_loss, reason = "a screen coordinate")]
                face.draw(img, &cell.ch.to_string(), x as f32, y.saturating_add(ascent), fg);
            }
            if cell.underline {
                img.fill(x, y.saturating_add(ch).saturating_sub(2), cw, 1, fg);
            }
        }
    }
}
