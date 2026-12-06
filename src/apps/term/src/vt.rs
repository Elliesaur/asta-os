//! The terminal's screen: a grid of cells, and a parser for the escape
//! sequences programs send (the xterm subset that shells, editors and
//! Claude Code use). Anything unknown is ignored, never an error.

#![allow(clippy::indexing_slicing, clippy::arithmetic_side_effects, reason = "grid indices are kept inside rows x cols by clamping after every move; overflow checks stay on in release")]

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Color {
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Cell { ch: ' ', fg: Color::Default, bg: Color::Default, bold: false, underline: false, reverse: false }
    }
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    row: usize,
    col: usize,
    pen: Pen,
}

#[derive(Clone, Copy)]
struct Pen {
    fg: Color,
    bg: Color,
    bold: bool,
    underline: bool,
    reverse: bool,
}

impl Default for Pen {
    fn default() -> Self {
        Pen { fg: Color::Default, bg: Color::Default, bold: false, underline: false, reverse: false }
    }
}

enum State {
    Ground,
    Escape,
    Csi(Vec<u8>),
    Osc(Vec<u8>),
    Charset,
}

pub struct Screen {
    pub rows: usize,
    pub cols: usize,
    pub grid: Vec<Vec<Cell>>,
    alt: Option<Vec<Vec<Cell>>>,
    cur: Cursor,
    saved: Cursor,
    top: usize,
    bottom: usize, // scroll region, inclusive
    wrap_next: bool,
    pub cursor_visible: bool,
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub title: String,
    state: State,
    utf8: Vec<u8>,
    /// Bytes to send back to the program (answers to its queries).
    pub replies: Vec<u8>,
    pub dirty: Vec<bool>,
    pub scrollback: Vec<Vec<Cell>>,
    /// Lines ever moved into the scrollback: a scrolled-up view moves by
    /// how much this grew, so it stays on the same text.
    pub pushed: usize,
    /// The program asked for mouse reports (modes 1000, 1002, 1003), and
    /// for the SGR form of them (1006).
    pub mouse: bool,
    pub mouse_sgr: bool,
}

impl Screen {
    pub fn new(rows: usize, cols: usize) -> Screen {
        Screen {
            rows,
            cols,
            grid: vec![vec![Cell::default(); cols]; rows],
            alt: None,
            cur: Cursor::default(),
            saved: Cursor::default(),
            top: 0,
            bottom: rows.saturating_sub(1),
            wrap_next: false,
            cursor_visible: true,
            app_cursor: false,
            bracketed_paste: false,
            title: String::new(),
            state: State::Ground,
            utf8: Vec::new(),
            replies: Vec::new(),
            dirty: vec![true; rows],
            scrollback: Vec::new(),
            pushed: 0,
            mouse: false,
            mouse_sgr: false,
        }
    }

    /// A new size (the window was resized). Rows that no longer fit leave
    /// from the top (into the scrollback, on the main screen) so the cursor
    /// stays visible; new rows are blank at the bottom; lines are cut or
    /// padded, not re-wrapped. The scroll region resets, as in xterm.
    pub fn resize(&mut self, rows: usize, cols: usize) {
        let (rows, cols) = (rows.max(1), cols.max(1));
        if (rows, cols) == (self.rows, self.cols) {
            return;
        }
        let fit = |grid: &mut Vec<Vec<Cell>>, cursor_row: usize, mut keep: Option<&mut Vec<Vec<Cell>>>| -> usize {
            let mut row = cursor_row;
            while grid.len() > rows {
                // Drop blank lines below the cursor first, then lines from the top.
                if grid.len() > row + 1 && grid.last().is_some_and(|l| l.iter().all(|c| *c == Cell::default())) {
                    grid.pop();
                    continue;
                }
                let line = grid.remove(0);
                row = row.saturating_sub(1);
                if let Some(back) = keep.as_deref_mut() {
                    back.push(line);
                }
            }
            while grid.len() < rows {
                grid.push(vec![Cell::default(); cols]);
            }
            for line in grid.iter_mut() {
                line.resize(cols, Cell::default());
            }
            row
        };
        if let Some(alt) = self.alt.as_mut() {
            // The main screen keeps its own lines while a full-screen program runs.
            let saved_row = fit(alt, self.saved.row, None);
            self.saved.row = saved_row;
            self.cur.row = fit(&mut self.grid, self.cur.row, None);
        } else {
            let before = self.scrollback.len();
            self.cur.row = fit(&mut self.grid, self.cur.row, Some(&mut self.scrollback));
            self.pushed = self.pushed.wrapping_add(self.scrollback.len().saturating_sub(before));
            let over = self.scrollback.len().saturating_sub(2000);
            self.scrollback.drain(..over);
        }
        self.rows = rows;
        self.cols = cols;
        self.top = 0;
        self.bottom = rows - 1;
        self.wrap_next = false;
        self.clamp();
        self.saved.row = self.saved.row.min(rows - 1);
        self.saved.col = self.saved.col.min(cols - 1);
        self.dirty = vec![true; rows];
    }

    pub fn cursor(&self) -> (usize, usize) {
        (self.cur.row, self.cur.col)
    }

    /// The visible text, one line per row (for tests and tools).
    pub fn text(&self) -> String {
        self.grid.iter().map(|r| r.iter().map(|c| c.ch).collect::<String>().trim_end().to_string()).collect::<Vec<_>>().join("\n")
    }

    fn blank(&self) -> Cell {
        Cell { bg: self.cur.pen.bg, ..Cell::default() }
    }

    fn mark(&mut self, row: usize) {
        if let Some(d) = self.dirty.get_mut(row) {
            *d = true;
        }
    }

    fn mark_all(&mut self) {
        self.dirty.iter_mut().for_each(|d| *d = true);
    }

    fn clamp(&mut self) {
        self.cur.row = self.cur.row.min(self.rows.saturating_sub(1));
        self.cur.col = self.cur.col.min(self.cols.saturating_sub(1));
    }

    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            let line = self.grid.remove(self.top);
            if self.top == 0 && self.alt.is_none() {
                self.scrollback.push(line);
                self.pushed = self.pushed.wrapping_add(1);
                if self.scrollback.len() > 2000 {
                    self.scrollback.remove(0);
                }
            }
            let blank = vec![self.blank(); self.cols];
            self.grid.insert(self.bottom, blank);
        }
        for r in self.top..=self.bottom {
            self.mark(r);
        }
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n.min(self.rows) {
            self.grid.remove(self.bottom);
            let blank = vec![self.blank(); self.cols];
            self.grid.insert(self.top, blank);
        }
        for r in self.top..=self.bottom {
            self.mark(r);
        }
    }

    fn newline(&mut self) {
        if self.cur.row == self.bottom {
            self.scroll_up(1);
        } else if self.cur.row + 1 < self.rows {
            self.cur.row += 1;
        }
    }

    fn put(&mut self, c: char) {
        if self.wrap_next {
            self.cur.col = 0;
            self.newline();
            self.wrap_next = false;
        }
        let p = self.cur.pen;
        let (r, col) = (self.cur.row, self.cur.col);
        self.grid[r][col] = Cell { ch: c, fg: p.fg, bg: p.bg, bold: p.bold, underline: p.underline, reverse: p.reverse };
        self.mark(r);
        if self.cur.col + 1 >= self.cols {
            self.wrap_next = true;
        } else {
            self.cur.col += 1;
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.byte(b);
        }
    }

    fn byte(&mut self, b: u8) {
        match std::mem::replace(&mut self.state, State::Ground) {
            State::Ground => self.ground(b),
            State::Escape => self.escape(b),
            State::Csi(mut buf) => {
                if (0x40..=0x7e).contains(&b) {
                    self.csi(&buf, b);
                } else if buf.len() < 64 {
                    buf.push(b);
                    self.state = State::Csi(buf);
                }
            }
            State::Osc(mut buf) => match b {
                0x07 => self.osc(&buf),
                0x1b => self.osc(&buf), // ESC \ ends it; the backslash is ignored next
                _ if buf.len() < 512 => {
                    buf.push(b);
                    self.state = State::Osc(buf);
                }
                _ => self.state = State::Osc(buf),
            },
            State::Charset => {}
        }
    }

    fn ground(&mut self, b: u8) {
        match b {
            0x1b => self.state = State::Escape,
            b'\r' => {
                self.cur.col = 0;
                self.wrap_next = false;
            }
            b'\n' | 0x0b | 0x0c => {
                self.newline();
                self.wrap_next = false;
            }
            0x08 => {
                self.cur.col = self.cur.col.saturating_sub(1);
                self.wrap_next = false;
            }
            b'\t' => {
                self.cur.col = ((self.cur.col / 8) + 1) * 8;
                self.clamp();
            }
            0x00..=0x1f | 0x7f => {}
            0x20..=0x7e => {
                self.utf8.clear();
                self.put(char::from(b));
            }
            _ => {
                self.utf8.push(b);
                match std::str::from_utf8(&self.utf8) {
                    Ok(s) => {
                        let c = s.chars().next().unwrap_or('?');
                        self.utf8.clear();
                        self.put(c);
                    }
                    Err(e) if e.error_len().is_some() || self.utf8.len() >= 4 => {
                        self.utf8.clear();
                        self.put('\u{fffd}');
                    }
                    Err(_) => {}
                }
            }
        }
    }

    fn escape(&mut self, b: u8) {
        match b {
            b'[' => self.state = State::Csi(Vec::new()),
            b']' => self.state = State::Osc(Vec::new()),
            b'(' | b')' | b'*' | b'+' => self.state = State::Charset,
            b'7' => self.saved = self.cur,
            b'8' => {
                self.cur = self.saved;
                self.clamp();
            }
            b'D' => self.newline(),
            b'E' => {
                self.cur.col = 0;
                self.newline();
            }
            b'M' => {
                if self.cur.row == self.top {
                    self.scroll_down(1);
                } else {
                    self.cur.row = self.cur.row.saturating_sub(1);
                }
            }
            b'c' => *self = Screen::new(self.rows, self.cols),
            _ => {}
        }
    }

    fn osc(&mut self, buf: &[u8]) {
        let text = String::from_utf8_lossy(buf);
        let (code, rest) = text.split_once(';').unwrap_or((&text, ""));
        match code {
            "0" | "2" => self.title = rest.chars().take(200).collect(),
            // Background colour query (Claude Code asks, to pick a theme).
            "11" if rest == "?" => self.replies.extend_from_slice(b"\x1b]11;rgb:1e1e/2323/2929\x1b\\"),
            "10" if rest == "?" => self.replies.extend_from_slice(b"\x1b]10;rgb:e8e8/eaea/eded\x1b\\"),
            _ => {}
        }
    }

    fn params(buf: &[u8]) -> (Option<u8>, Vec<usize>) {
        let (prefix, body) = match buf.first() {
            Some(p @ (b'?' | b'>' | b'<' | b'=')) => (Some(*p), &buf[1..]),
            _ => (None, buf),
        };
        let params = String::from_utf8_lossy(body)
            .split([';', ':'])
            .map(|p| p.parse::<usize>().unwrap_or(0).min(10_000))
            .collect();
        (prefix, params)
    }

    fn erase_cells(&mut self, row: usize, from: usize, to: usize) {
        let blank = self.blank();
        if let Some(r) = self.grid.get_mut(row) {
            for c in r.iter_mut().take(to.min(self.cols)).skip(from) {
                *c = blank;
            }
        }
        self.mark(row);
    }

    fn csi(&mut self, buf: &[u8], fin: u8) {
        let (prefix, p) = Self::params(buf);
        let arg = |i: usize, d: usize| p.get(i).copied().filter(|v| *v != 0).unwrap_or(d);
        self.wrap_next = false;
        match (prefix, fin) {
            (None, b'A') => self.cur.row = self.cur.row.saturating_sub(arg(0, 1)).max(if self.cur.row >= self.top { self.top } else { 0 }),
            (None, b'B') => self.cur.row = (self.cur.row + arg(0, 1)).min(if self.cur.row <= self.bottom { self.bottom } else { self.rows - 1 }),
            (None, b'C') => self.cur.col += arg(0, 1),
            (None, b'D') => self.cur.col = self.cur.col.saturating_sub(arg(0, 1)),
            (None, b'E') => {
                self.cur.row += arg(0, 1);
                self.cur.col = 0;
            }
            (None, b'F') => {
                self.cur.row = self.cur.row.saturating_sub(arg(0, 1));
                self.cur.col = 0;
            }
            (None, b'G') | (None, b'`') => self.cur.col = arg(0, 1) - 1,
            (None, b'd') => self.cur.row = arg(0, 1) - 1,
            (None, b'H') | (None, b'f') => {
                self.cur.row = arg(0, 1) - 1;
                self.cur.col = arg(1, 1) - 1;
            }
            (None, b'J') => {
                let (r, c) = (self.cur.row, self.cur.col);
                match p.first().copied().unwrap_or(0) {
                    0 => {
                        self.erase_cells(r, c, self.cols);
                        for row in r + 1..self.rows {
                            self.erase_cells(row, 0, self.cols);
                        }
                    }
                    1 => {
                        for row in 0..r {
                            self.erase_cells(row, 0, self.cols);
                        }
                        self.erase_cells(r, 0, c + 1);
                    }
                    _ => {
                        for row in 0..self.rows {
                            self.erase_cells(row, 0, self.cols);
                        }
                    }
                }
            }
            (None, b'K') => {
                let (r, c) = (self.cur.row, self.cur.col);
                match p.first().copied().unwrap_or(0) {
                    0 => self.erase_cells(r, c, self.cols),
                    1 => self.erase_cells(r, 0, c + 1),
                    _ => self.erase_cells(r, 0, self.cols),
                }
            }
            (None, b'X') => {
                let (r, c) = (self.cur.row, self.cur.col);
                self.erase_cells(r, c, c + arg(0, 1));
            }
            (None, b'@') | (None, b'P') => {
                let (r, c, n) = (self.cur.row, self.cur.col, arg(0, 1).min(self.cols));
                let blank = self.blank();
                let row = &mut self.grid[r];
                for _ in 0..n {
                    if fin == b'@' {
                        row.insert(c, blank);
                        row.truncate(self.cols);
                    } else if c < row.len() {
                        row.remove(c);
                        row.push(blank);
                    }
                }
                self.mark(r);
            }
            (None, b'L') | (None, b'M') => {
                if (self.top..=self.bottom).contains(&self.cur.row) {
                    let saved = self.top;
                    self.top = self.cur.row;
                    if fin == b'L' {
                        self.scroll_down(arg(0, 1));
                    } else {
                        self.scroll_up(arg(0, 1));
                    }
                    self.top = saved;
                }
            }
            (None, b'S') => self.scroll_up(arg(0, 1)),
            (None, b'T') => self.scroll_down(arg(0, 1)),
            (None, b'r') => {
                let (t, b) = (arg(0, 1) - 1, arg(1, self.rows) - 1);
                if t < b && b < self.rows {
                    self.top = t;
                    self.bottom = b;
                }
                self.cur.row = 0;
                self.cur.col = 0;
            }
            (None, b'm') => self.sgr(&p),
            (None, b's') => self.saved = self.cur,
            (None, b'u') => self.cur = self.saved,
            (None, b'n') if p.first() == Some(&6) => {
                let reply = format!("\x1b[{};{}R", self.cur.row + 1, self.cur.col + 1);
                self.replies.extend_from_slice(reply.as_bytes());
            }
            (None, b'n') if p.first() == Some(&5) => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, b'c') => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            (Some(b'>'), b'c') => self.replies.extend_from_slice(b"\x1b[>0;10;1c"),
            (None, b't') if p.first() == Some(&18) => {
                let reply = format!("\x1b[8;{};{}t", self.rows, self.cols);
                self.replies.extend_from_slice(reply.as_bytes());
            }
            (Some(b'?'), b'h') | (Some(b'?'), b'l') => {
                let on = fin == b'h';
                for mode in &p {
                    match mode {
                        1 => self.app_cursor = on,
                        25 => self.cursor_visible = on,
                        2004 => self.bracketed_paste = on,
                        47 | 1047 | 1049 => self.alt_screen(on),
                        1000 | 1002 | 1003 => self.mouse = on,
                        1006 => self.mouse_sgr = on,
                        _ => {}
                    }
                }
                self.mark_all();
            }
            _ => {}
        }
        self.clamp();
    }

    /// A full-screen program has the screen (it keeps no scrollback).
    pub fn on_alt(&self) -> bool {
        self.alt.is_some()
    }

    fn alt_screen(&mut self, on: bool) {
        match (on, self.alt.is_some()) {
            (true, false) => {
                self.saved = self.cur;
                let blank = vec![vec![Cell::default(); self.cols]; self.rows];
                self.alt = Some(std::mem::replace(&mut self.grid, blank));
            }
            (false, true) => {
                if let Some(main) = self.alt.take() {
                    self.grid = main;
                }
                self.cur = self.saved;
            }
            _ => {}
        }
        self.mark_all();
    }

    fn sgr(&mut self, p: &[usize]) {
        if p.is_empty() {
            self.cur.pen = Pen::default();
            return;
        }
        let mut i = 0;
        let pen = &mut self.cur.pen;
        let color = |i: &mut usize| -> Option<Color> {
            match p.get(*i + 1) {
                Some(5) => {
                    *i += 2;
                    p.get(*i).map(|v| Color::Index(u8::try_from(*v).unwrap_or(0)))
                }
                Some(2) => {
                    *i += 4;
                    let c = |k: usize| u8::try_from(p.get(k).copied().unwrap_or(0)).unwrap_or(255);
                    Some(Color::Rgb(c(*i - 2), c(*i - 1), c(*i)))
                }
                _ => None,
            }
        };
        while i < p.len() {
            match p[i] {
                0 => *pen = Pen::default(),
                1 => pen.bold = true,
                4 => pen.underline = true,
                7 => pen.reverse = true,
                22 => pen.bold = false,
                24 => pen.underline = false,
                27 => pen.reverse = false,
                n @ 30..=37 => pen.fg = Color::Index(u8::try_from(n - 30).unwrap_or(7)),
                38 => {
                    if let Some(c) = color(&mut i) {
                        pen.fg = c;
                    }
                }
                39 => pen.fg = Color::Default,
                n @ 40..=47 => pen.bg = Color::Index(u8::try_from(n - 40).unwrap_or(0)),
                48 => {
                    if let Some(c) = color(&mut i) {
                        pen.bg = c;
                    }
                }
                49 => pen.bg = Color::Default,
                n @ 90..=97 => pen.fg = Color::Index(u8::try_from(n - 90 + 8).unwrap_or(15)),
                n @ 100..=107 => pen.bg = Color::Index(u8::try_from(n - 100 + 8).unwrap_or(8)),
                _ => {}
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_moves_and_erases() {
        let mut s = Screen::new(5, 20);
        s.feed(b"hello\r\nworld\x1b[1;3HX\x1b[2;1H\x1b[K");
        assert_eq!(s.text(), "heXlo\n\n\n\n");
        s.feed("\x1b[3;1Hcafé ─".as_bytes());
        assert!(s.text().contains("café ─"));
    }

    #[test]
    fn scrolling_and_wrapping() {
        let mut s = Screen::new(3, 5);
        s.feed(b"1\r\n2\r\n3\r\n4");
        assert_eq!(s.text(), "2\n3\n4");
        assert_eq!(s.scrollback.len(), 1);
        s.feed(b"\r\nabcdefg");
        assert_eq!(s.text(), "4\nabcde\nfg");
    }

    #[test]
    fn queries_get_answers() {
        let mut s = Screen::new(24, 80);
        s.feed(b"\x1b[5;7H\x1b[6n\x1b[c\x1b]11;?\x07");
        let r = String::from_utf8_lossy(&s.replies).to_string();
        assert!(r.contains("\x1b[5;7R") && r.contains("\x1b[?62;22c") && r.contains("]11;rgb:"));
    }

    #[test]
    fn resizing_keeps_the_cursor_line() {
        let mut s = Screen::new(4, 10);
        s.feed(b"one\r\ntwo\r\nthree\r\nfour");
        s.resize(2, 6);
        assert_eq!(s.text(), "three\nfour");
        assert_eq!(s.cursor(), (1, 4));
        assert_eq!(s.scrollback.len(), 2);
        s.resize(5, 20);
        assert_eq!((s.rows, s.cols, s.grid.len(), s.grid[0].len()), (5, 20, 5, 20));
        s.feed(b"\r\nfive");
        assert_eq!(s.text().trim_end(), "three\nfour\nfive");
    }

    #[test]
    fn counts_lines_pushed_and_notes_mouse_modes() {
        let mut s = Screen::new(2, 10);
        s.feed(b"a\r\nb\r\nc\r\nd");
        assert_eq!((s.pushed, s.scrollback.len()), (2, 2));
        s.feed(b"\x1b[?1000;1006h");
        assert!(s.mouse && s.mouse_sgr && !s.on_alt());
        s.feed(b"\x1b[?1049h\r\n\r\n\r\n");
        assert!(s.on_alt());
        assert_eq!(s.pushed, 2);
        s.feed(b"\x1b[?1049l\x1b[?1000l");
        assert!(!s.mouse && !s.on_alt());
    }

    #[test]
    fn alt_screen_restores() {
        let mut s = Screen::new(3, 10);
        s.feed(b"main\x1b[?1049h\x1b[2Jalt\x1b[?1049l");
        assert_eq!(s.text(), "main\n\n");
    }

    #[test]
    fn hostile_input_is_harmless() {
        let mut s = Screen::new(4, 4);
        s.feed(b"\x1b[99999;99999H\x1b[99999@\x1b[999999X\x1b[0;0r\x1b[38;2m\x1b[38;5m\xff\xfe");
        s.feed(&[0x1b, b'['].repeat(1000));
        s.feed(b"\x1b]0;");
        s.feed(&[b'x'; 10_000]);
        assert_eq!(s.grid.len(), 4);
    }
}
