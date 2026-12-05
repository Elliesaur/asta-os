//! The Elm-style app loop: the app is a state; `view` builds a widget tree
//! from it; clicks and keys become messages; `update` changes the state; the
//! window redraws. Layout is rows and columns sharing space by weight.

use crate::draw::{Image, Text};
use crate::font::Font;
use crate::keys::{self, Mods};
use crate::window::{Event, Window};

pub enum Widget<M> {
    /// Children stacked top to bottom (or left to right for Row), sharing
    /// space by their weights.
    Column(Vec<(u32, Widget<M>)>),
    Row(Vec<(u32, Widget<M>)>),
    Button { label: String, msg: M, accent: bool },
    /// Right-aligned text in a display box (a calculator's screen).
    Display { text: String, small: String },
    Label(String),
}

pub trait App {
    type Msg: Clone;
    fn title(&self) -> String;
    fn view(&self) -> Widget<Self::Msg>;
    fn update(&mut self, msg: Self::Msg);
    /// A key press, as a character (if it makes one) and its code.
    fn key(&self, ch: Option<char>, code: u32, mods: Mods) -> Option<Self::Msg>;
    /// A line of state for tests and tools (`ASTA_APP_STATE=path`).
    fn state(&self) -> String {
        String::new()
    }
}

struct Area<M> {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    msg: Option<M>,
}

const BG: u32 = 0xff1e_2329;
const BUTTON: u32 = 0xff2c_333c;
const BUTTON_HOVER: u32 = 0xff3a_4350;
const ACCENT: u32 = 0xff3b_6ea5;
const ACCENT_HOVER: u32 = 0xff4a_80bb;
const FG: u32 = 0xffe8_eaed;
const DIM: u32 = 0xff9a_a3ad;

struct Painter<'a, M> {
    img: &'a mut Image,
    text: &'a mut Text,
    big: &'a mut Text,
    areas: Vec<Area<M>>,
    hover: (f64, f64),
}

fn split(total: i32, weights: &[u32]) -> Vec<(i32, i32)> {
    let sum: u32 = weights.iter().sum::<u32>().max(1);
    let mut out = Vec::new();
    let mut at = 0i32;
    let mut acc = 0u32;
    for w in weights {
        acc = acc.saturating_add(*w);
        let end = i32::try_from(i64::from(total).saturating_mul(i64::from(acc)).checked_div(i64::from(sum)).unwrap_or(0)).unwrap_or(total);
        out.push((at, end.saturating_sub(at)));
        at = end;
    }
    out
}

impl<M: Clone> Painter<'_, M> {
    fn hovered(&self, x: i32, y: i32, w: i32, h: i32) -> bool {
        let (hx, hy) = self.hover;
        hx >= f64::from(x) && hx < f64::from(x.saturating_add(w)) && hy >= f64::from(y) && hy < f64::from(y.saturating_add(h))
    }

    fn paint(&mut self, wdg: &Widget<M>, x: i32, y: i32, w: i32, h: i32) {
        const GAP: i32 = 6;
        match wdg {
            Widget::Column(children) | Widget::Row(children) => {
                let column = matches!(wdg, Widget::Column(_));
                let weights: Vec<u32> = children.iter().map(|(w, _)| *w).collect();
                let parts = split(if column { h } else { w }, &weights);
                for ((at, len), (_, child)) in parts.into_iter().zip(children) {
                    if column {
                        self.paint(child, x, y.saturating_add(at), w, len.saturating_sub(GAP / 2));
                    } else {
                        self.paint(child, x.saturating_add(at), y, len.saturating_sub(GAP / 2), h);
                    }
                }
            }
            Widget::Button { label, msg, accent } => {
                let hot = self.hovered(x, y, w, h);
                let color = match (accent, hot) {
                    (true, true) => ACCENT_HOVER,
                    (true, false) => ACCENT,
                    (false, true) => BUTTON_HOVER,
                    (false, false) => BUTTON,
                };
                self.img.frame(x, y, w, h, color, 0xff14_181d);
                let tw = self.text.measure(label);
                #[allow(clippy::cast_possible_truncation, reason = "text sizes are small")]
                let (tx, base) = (f64::from(x) + (f64::from(w) - f64::from(tw)) / 2.0, y.saturating_add(h / 2).saturating_add((self.text.ascent * 0.35) as i32));
                #[allow(clippy::cast_possible_truncation, reason = "a screen coordinate")]
                self.text.draw(self.img, label, tx as f32, base, FG);
                self.areas.push(Area { x, y, w, h, msg: Some(msg.clone()) });
            }
            Widget::Display { text, small } => {
                self.img.frame(x, y, w, h, 0xff12_161a, 0xff3b_6ea5);
                let tw = self.big.measure(text);
                #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "screen coordinates")]
                let tx = (x.saturating_add(w).saturating_sub(14)) as f32 - tw;
                #[allow(clippy::cast_possible_truncation, reason = "a screen coordinate")]
                let base = y.saturating_add(h).saturating_sub(16);
                self.big.draw(self.img, text, tx, base, FG);
                let sw = self.text.measure(small);
                #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "screen coordinates")]
                let sx = (x.saturating_add(w).saturating_sub(14)) as f32 - sw;
                #[allow(clippy::cast_possible_truncation, reason = "a screen coordinate")]
                let sb = y.saturating_add(8).saturating_add(self.text.ascent as i32);
                self.text.draw(self.img, small, sx, sb, DIM);
            }
            Widget::Label(s) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, reason = "screen coordinates")]
                self.text.draw(self.img, s, x as f32 + 4.0, y.saturating_add(h / 2).saturating_add(6), DIM);
            }
        }
    }
}

/// Run an app in a window until it's closed.
pub fn run<A: App>(mut app: A, app_id: &str, width: u32, height: u32) -> Result<(), String> {
    let mut window = Window::open(&app.title(), app_id, width, height)?;
    let mut text = Text::new(Font::load(crate::SANS)?, 20.0);
    let mut big = Text::new(Font::load(crate::SANS)?, 40.0);
    let mut img = Image::new(width, height);
    let mut areas: Vec<Area<A::Msg>> = Vec::new();
    let mut pointer = (-1.0, -1.0);
    let mut mods = Mods::default();
    let mut dirty = true;
    let mut title = app.title();
    let state_path = std::env::var("ASTA_APP_STATE").ok();
    if let Some(p) = &state_path {
        let _ = std::fs::write(p, app.state());
    }
    loop {
        let mut fds = [asta_sys::PollFd::new(window.fd(), asta_sys::POLLIN)];
        let _ = asta_sys::poll(&mut fds, window.repeat_timeout());
        let [wfd] = fds;
        let mut events = if wfd.revents != 0 { window.dispatch()? } else { Vec::new() };
        events.extend(window.key_repeats());
        for ev in events {
            let msg = match ev {
                Event::Close => return Ok(()),
                Event::Configure { width: w, height: h } => {
                    if w > 0 && h > 0 && (w, h) != (img.w, img.h) {
                        img.resize(w.min(4096), h.min(4096));
                        dirty = true;
                    }
                    None
                }
                Event::Pointer { x, y } => {
                    pointer = (x, y);
                    dirty = true;
                    None
                }
                Event::Button { code: 0x110, pressed: true } => areas
                    .iter()
                    .find(|a| pointer.0 >= f64::from(a.x) && pointer.0 < f64::from(a.x.saturating_add(a.w)) && pointer.1 >= f64::from(a.y) && pointer.1 < f64::from(a.y.saturating_add(a.h)))
                    .and_then(|a| a.msg.clone()),
                Event::Key { code, pressed } => {
                    if mods.update(code, pressed) || !pressed {
                        None
                    } else {
                        let ch = if mods.ctrl { None } else { keys::char_for(code, mods.shift) };
                        app.key(ch, code, mods)
                    }
                }
                Event::Frame => {
                    dirty = true;
                    None
                }
                _ => None,
            };
            if let Some(m) = msg {
                app.update(m);
                dirty = true;
                if let Some(p) = &state_path {
                    let _ = std::fs::write(p, app.state());
                }
            }
        }
        if dirty && window.configured() && !window.waiting_for_frame() {
            img.fill(0, 0, i32::try_from(img.w).unwrap_or(0), i32::try_from(img.h).unwrap_or(0), BG);
            let mut p = Painter { img: &mut img, text: &mut text, big: &mut big, areas: Vec::new(), hover: pointer };
            let (w, h) = (i32::try_from(p.img.w).unwrap_or(0), i32::try_from(p.img.h).unwrap_or(0));
            p.paint(&app.view(), 10, 10, w.saturating_sub(20), h.saturating_sub(20));
            areas = p.areas;
            window.present(&img)?;
            dirty = false;
            let t = app.title();
            if t != title {
                window.set_title(&t);
                title = t;
            }
        }
    }
}
