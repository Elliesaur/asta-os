//! A Wayland window: connect, make an xdg_toplevel, show images, and turn
//! the compositor's messages into simple events. Also the clipboard
//! (`copy`, `paste`): text through wl_data_device, which the compositor
//! shares with the host when the VM has a SPICE agent channel.

use crate::draw::Image;
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use wayland_wire::{Connection, Out};

pub enum Event {
    /// The compositor chose a size (0 means "you choose").
    Configure { width: u32, height: u32 },
    Key { code: u32, pressed: bool },
    Pointer { x: f64, y: f64 },
    Button { code: u32, pressed: bool },
    Scroll(f64),
    Focus(bool),
    /// The previous frame is on screen: a good moment to draw the next.
    Frame,
    Close,
}

// Object ids (we allocate client ids ourselves, from 2 up).
const REGISTRY: u32 = 2;
const SYNC: u32 = 3;
const COMPOSITOR: u32 = 4;
const SHM: u32 = 5;
const WM: u32 = 6;
const SEAT: u32 = 7;
const SURFACE: u32 = 8;
const XDG_SURFACE: u32 = 9;
const TOPLEVEL: u32 = 10;
const POINTER: u32 = 11;
const KEYBOARD: u32 = 12;
const DATA_MANAGER: u32 = 13;
const DATA_DEVICE: u32 = 14;
/// Ids are handed out in order with no gaps, as libwayland's servers (sway,
/// KWin) insist: the constants above are in the order their objects are made.
const FIRST_FREE: u32 = 15;

/// Text types, best first (what Asta's compositor and other apps use).
const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];
/// The most text a paste takes.
const MAX_PASTE: usize = 1024 * 1024;

struct Buffer {
    id: u32,
    offset: u64,
    busy: bool,
}

pub struct Window {
    conn: Connection,
    next_id: u32,
    pool: Option<(u32, File, u32, u32)>, // id, file, width, height
    buffers: Vec<Buffer>,
    frame_pending: Option<u32>,
    pub width: u32,
    pub height: u32,
    configured: bool,
    clipboard: bool,
    /// Offers announced by the compositor, with their types, not yet the selection.
    offers: HashMap<u32, Vec<String>>,
    /// The selection's offer, if there is one.
    selection: Option<(u32, Vec<String>)>,
    /// Our own data sources (what we copied), until cancelled.
    sources: HashMap<u32, String>,
    /// Our newest source: while it lives, the selection is ours.
    own: Option<u32>,
    serial: u32,
    /// Key repeat, as the compositor asked (keys per second, delay in ms).
    repeat_rate: u32,
    repeat_delay: u32,
    /// The key being held, and when it next repeats.
    held: Option<(u32, Instant)>,
}

/// Keys that never repeat (modifiers and locks).
fn repeats(code: u32) -> bool {
    !matches!(code, 29 | 42 | 54 | 56 | 58 | 69 | 70 | 97 | 100 | 125 | 126)
}

impl Window {
    pub fn open(title: &str, app_id: &str, width: u32, height: u32) -> Result<Window, String> {
        let path = std::env::var("WAYLAND_DISPLAY").map(|d| if d.starts_with('/') { d } else { format!("/run/wayland/{}", d) }).unwrap_or_else(|_unset| "/run/wayland/wayland-0".into());
        let stream = UnixStream::connect(&path).map_err(|e| format!("{}: {}", path, e))?;
        let mut w = Window {
            conn: Connection::new(stream),
            next_id: FIRST_FREE,
            pool: None,
            buffers: Vec::new(),
            frame_pending: None,
            width,
            height,
            configured: false,
            clipboard: false,
            offers: HashMap::new(),
            selection: None,
            sources: HashMap::new(),
            own: None,
            serial: 0,
            repeat_rate: 25,
            repeat_delay: 500,
            held: None,
        };
        let e = |e: wayland_wire::WireError| e.to_string();
        w.conn.send(Out::new(1, 1).uint(REGISTRY)).map_err(e)?;
        w.conn.send(Out::new(1, 0).uint(SYNC)).map_err(e)?;
        w.conn.flush().map_err(e)?;
        let mut globals: HashMap<String, u32> = HashMap::new();
        'reg: loop {
            w.conn.fill().map_err(e)?;
            while let Some(mut m) = w.conn.next_message().map_err(e)? {
                match (m.object, m.opcode) {
                    (REGISTRY, 0) => {
                        let (name, iface) = (m.uint().map_err(e)?, m.string().map_err(e)?.unwrap_or_default());
                        globals.insert(iface, name);
                    }
                    (SYNC, 0) => break 'reg,
                    _ => {}
                }
            }
        }
        let need = |n: &str| globals.get(n).copied().ok_or(format!("the compositor has no {}", n));
        for (iface, version, id) in [("wl_compositor", 4, COMPOSITOR), ("wl_shm", 1, SHM), ("xdg_wm_base", 1, WM), ("wl_seat", 5, SEAT)] {
            let name = need(iface)?;
            w.conn.send(Out::new(REGISTRY, 0).uint(name).string(iface).uint(version).uint(id)).map_err(e)?;
        }
        w.conn.send(Out::new(COMPOSITOR, 0).uint(SURFACE)).map_err(e)?;
        w.conn.send(Out::new(WM, 2).uint(XDG_SURFACE).object(SURFACE)).map_err(e)?;
        w.conn.send(Out::new(XDG_SURFACE, 1).uint(TOPLEVEL)).map_err(e)?;
        w.conn.send(Out::new(SEAT, 0).uint(POINTER)).map_err(e)?;
        w.conn.send(Out::new(SEAT, 1).uint(KEYBOARD)).map_err(e)?;
        // The clipboard, if the compositor has one (an older one may not).
        if let Some(name) = globals.get("wl_data_device_manager") {
            w.conn.send(Out::new(REGISTRY, 0).uint(*name).string("wl_data_device_manager").uint(1).uint(DATA_MANAGER)).map_err(e)?;
            w.conn.send(Out::new(DATA_MANAGER, 1).uint(DATA_DEVICE).object(SEAT)).map_err(e)?;
            w.clipboard = true;
        } else {
            w.next_id = DATA_MANAGER;
        }
        w.conn.send(Out::new(TOPLEVEL, 2).string(title)).map_err(e)?;
        w.conn.send(Out::new(TOPLEVEL, 3).string(app_id)).map_err(e)?;
        w.conn.send(Out::new(SURFACE, 6)).map_err(e)?;
        w.conn.flush().map_err(e)?;
        Ok(w)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.conn.stream.as_fd()
    }

    pub fn configured(&self) -> bool {
        self.configured
    }

    pub fn set_title(&mut self, title: &str) {
        let _ = self.conn.send(Out::new(TOPLEVEL, 2).string(title));
        let _ = self.conn.flush();
    }

    fn alloc(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Read and translate everything the compositor sent.
    pub fn dispatch(&mut self) -> Result<Vec<Event>, String> {
        let e = |e: wayland_wire::WireError| e.to_string();
        let mut events = Vec::new();
        if !self.conn.fill().map_err(e)? {
            events.push(Event::Close);
            return Ok(events);
        }
        while let Some(mut m) = self.conn.next_message().map_err(e)? {
            match (m.object, m.opcode) {
                (1, 0) => {
                    let (_o, _c, msg) = (m.uint().map_err(e)?, m.uint().map_err(e)?, m.string().map_err(e)?);
                    return Err(format!("compositor error: {}", msg.unwrap_or_default()));
                }
                (WM, 0) => {
                    let serial = m.uint().map_err(e)?;
                    self.conn.send(Out::new(WM, 3).uint(serial)).map_err(e)?;
                }
                (TOPLEVEL, 0) => {
                    let (w, h) = (m.int().map_err(e)?, m.int().map_err(e)?);
                    events.push(Event::Configure { width: w.max(0).unsigned_abs(), height: h.max(0).unsigned_abs() });
                }
                (TOPLEVEL, 1) => events.push(Event::Close),
                (XDG_SURFACE, 0) => {
                    let serial = m.uint().map_err(e)?;
                    self.conn.send(Out::new(XDG_SURFACE, 4).uint(serial)).map_err(e)?;
                    if !self.configured {
                        self.configured = true;
                        events.push(Event::Frame);
                    }
                }
                (POINTER, 0) => {
                    let (_s, _surf, x, y) = (m.uint().map_err(e)?, m.uint().map_err(e)?, m.fixed().map_err(e)?, m.fixed().map_err(e)?);
                    events.push(Event::Pointer { x, y });
                }
                (POINTER, 2) => {
                    let (_t, x, y) = (m.uint().map_err(e)?, m.fixed().map_err(e)?, m.fixed().map_err(e)?);
                    events.push(Event::Pointer { x, y });
                }
                (POINTER, 3) => {
                    let (s, _t, code, state) = (m.uint().map_err(e)?, m.uint().map_err(e)?, m.uint().map_err(e)?, m.uint().map_err(e)?);
                    self.serial = s;
                    events.push(Event::Button { code, pressed: state == 1 });
                }
                (POINTER, 4) => {
                    let (_t, _axis, v) = (m.uint().map_err(e)?, m.uint().map_err(e)?, m.fixed().map_err(e)?);
                    events.push(Event::Scroll(v));
                }
                (KEYBOARD, 0) => {
                    // keymap: we use raw key codes; just close the fd.
                    let _ = self.conn.take_fd();
                }
                (KEYBOARD, 1) => events.push(Event::Focus(true)),
                (KEYBOARD, 2) => {
                    self.held = None;
                    events.push(Event::Focus(false));
                }
                (KEYBOARD, 3) => {
                    let (s, _t, code, state) = (m.uint().map_err(e)?, m.uint().map_err(e)?, m.uint().map_err(e)?, m.uint().map_err(e)?);
                    self.serial = s;
                    let pressed = state == 1;
                    if pressed && repeats(code) && self.repeat_rate > 0 {
                        self.held = Instant::now().checked_add(Duration::from_millis(u64::from(self.repeat_delay))).map(|at| (code, at));
                    } else if self.held.is_some_and(|(h, _)| h == code) {
                        self.held = None;
                    }
                    events.push(Event::Key { code, pressed });
                }
                (KEYBOARD, 5) => {
                    // repeat_info(rate, delay): rate 0 turns repeat off.
                    let (rate, delay) = (m.int().map_err(e)?, m.int().map_err(e)?);
                    self.repeat_rate = rate.max(0).unsigned_abs().min(1000);
                    self.repeat_delay = delay.max(0).unsigned_abs().min(10_000);
                    if self.repeat_rate == 0 {
                        self.held = None;
                    }
                }
                // The clipboard: offers, the selection, and our own sources.
                (DATA_DEVICE, 0) => {
                    let id = m.uint().map_err(e)?;
                    if self.offers.len() < 64 {
                        self.offers.insert(id, Vec::new());
                    }
                }
                (DATA_DEVICE, 5) => {
                    let id = m.uint().map_err(e)?;
                    if let Some((old, _)) = self.selection.take() {
                        if old != id {
                            self.conn.send(Out::new(old, 2)).map_err(e)?; // wl_data_offer.destroy
                        }
                    }
                    let types = self.offers.remove(&id);
                    for (stale, _) in self.offers.drain() {
                        self.conn.send(Out::new(stale, 2)).map_err(e)?;
                    }
                    self.selection = types.map(|t| (id, t));
                }
                (DATA_DEVICE, _) => {}
                (id, 0) if self.offers.contains_key(&id) => {
                    let mime = m.string().map_err(e)?.unwrap_or_default();
                    if let Some(types) = self.offers.get_mut(&id) {
                        if types.len() < 32 {
                            types.push(mime);
                        }
                    }
                }
                (id, 1) if self.sources.contains_key(&id) => {
                    // send(mime, fd): someone is pasting what we copied.
                    let _mime = m.string().map_err(e)?;
                    let fd = self.conn.take_fd().map_err(e)?;
                    if let Some(text) = self.sources.get(&id).cloned() {
                        std::thread::spawn(move || {
                            use std::io::Write;
                            let _ = File::from(fd).write_all(text.as_bytes());
                        });
                    }
                }
                (id, 2) if self.sources.contains_key(&id) => {
                    // cancelled: something else is the selection now.
                    self.sources.remove(&id);
                    if self.own == Some(id) {
                        self.own = None;
                    }
                    self.conn.send(Out::new(id, 1)).map_err(e)?; // wl_data_source.destroy
                }
                (id, _) if self.sources.contains_key(&id) => {} // target
                (id, 0) if Some(id) == self.frame_pending => {
                    self.frame_pending = None;
                    events.push(Event::Frame);
                }
                (id, 0) => {
                    // wl_buffer.release
                    if let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) {
                        b.busy = false;
                    }
                }
                _ => {}
            }
        }
        self.conn.flush().map_err(e)?;
        Ok(events)
    }

    /// Put text on the clipboard (it stays ours until something else is copied).
    pub fn copy(&mut self, text: &str) -> Result<(), String> {
        if !self.clipboard || text.is_empty() {
            return Ok(());
        }
        let e = |e: wayland_wire::WireError| e.to_string();
        let id = self.alloc();
        self.conn.send(Out::new(DATA_MANAGER, 0).uint(id)).map_err(e)?;
        for t in TEXT_TYPES {
            self.conn.send(Out::new(id, 0).string(t)).map_err(e)?;
        }
        self.conn.send(Out::new(DATA_DEVICE, 1).object(id).uint(self.serial)).map_err(e)?;
        self.conn.flush().map_err(e)?;
        self.sources.insert(id, text.chars().take(MAX_PASTE).collect());
        self.own = Some(id);
        Ok(())
    }

    /// The clipboard's text, if it has any (waits up to 3 s for it: from
    /// another app, or from the host through the compositor).
    pub fn paste(&mut self) -> Result<Option<String>, String> {
        // Ours: no need to ask (and asking ourselves would wait on ourselves).
        if let Some(text) = self.own.and_then(|id| self.sources.get(&id)) {
            return Ok(Some(text.clone()));
        }
        let Some((offer, types)) = &self.selection else { return Ok(None) };
        let Some(mime) = TEXT_TYPES.iter().find(|t| types.iter().any(|s| s == *t)) else { return Ok(None) };
        let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
        let e = |e: wayland_wire::WireError| e.to_string();
        self.conn.send_with_fd(Out::new(*offer, 1).string(mime), writer.into()).map_err(e)?;
        self.conn.flush().map_err(e)?;
        let mut out = Vec::new();
        let mut buf = [0u8; 16384];
        let start = std::time::Instant::now();
        loop {
            use std::io::Read;
            let left = 3000u128.saturating_sub(start.elapsed().as_millis());
            let mut fds = [asta_sys::PollFd::new(reader.as_fd(), asta_sys::POLLIN)];
            if left == 0 || !matches!(asta_sys::poll(&mut fds, i32::try_from(left).unwrap_or(3000)), Ok(n) if n > 0) {
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    out.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    if out.len() >= MAX_PASTE {
                        out.truncate(MAX_PASTE);
                        break;
                    }
                }
            }
        }
        Ok((!out.is_empty()).then(|| String::from_utf8_lossy(&out).into_owned()))
    }

    /// How long poll may wait before a held key is due to repeat (ms; -1
    /// when no key is held). Apps that want key repeat poll with this and
    /// then call `key_repeats`; games that read raw presses don't.
    pub fn repeat_timeout(&self) -> i32 {
        match self.held {
            None => -1,
            Some((_, at)) => i32::try_from(at.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(i32::MAX),
        }
    }

    /// The repeated presses of a held key that are due now.
    pub fn key_repeats(&mut self) -> Vec<Event> {
        let Some((code, at)) = self.held else { return Vec::new() };
        let now = Instant::now();
        if at > now {
            return Vec::new();
        }
        let every = Duration::from_millis(u64::from(1000u32.checked_div(self.repeat_rate).unwrap_or(40).max(1)));
        // One press per call: if we fell behind, catch up on time, not on keys.
        let next = at.checked_add(every).filter(|n| *n > now).or_else(|| now.checked_add(every));
        self.held = next.map(|n| (code, n));
        vec![Event::Key { code, pressed: true }]
    }

    pub fn waiting_for_frame(&self) -> bool {
        self.frame_pending.is_some()
    }

    fn ensure_pool(&mut self, w: u32, h: u32) -> Result<(), String> {
        if self.pool.as_ref().is_some_and(|p| p.2 == w && p.3 == h) {
            return Ok(());
        }
        let e = |e: wayland_wire::WireError| e.to_string();
        if let Some((id, _, _, _)) = self.pool.take() {
            for b in self.buffers.drain(..) {
                self.conn.send(Out::new(b.id, 0)).map_err(e)?;
            }
            self.conn.send(Out::new(id, 1)).map_err(e)?;
        }
        let one = u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4);
        let size = one.saturating_mul(2);
        let fd = asta_sys::drm::memfd("asta-window").map_err(|e| e.to_string())?;
        let file = File::from(fd);
        file.set_len(size).map_err(|e| e.to_string())?;
        let pool = self.alloc();
        let send_fd = file.try_clone().map_err(|e| e.to_string())?;
        self.conn.send_with_fd(Out::new(SHM, 0).uint(pool).int(i32::try_from(size).map_err(|e| e.to_string())?), send_fd.into()).map_err(e)?;
        for i in 0..2u64 {
            let id = self.alloc();
            let offset = one.saturating_mul(i);
            let (wi, hi) = (i32::try_from(w).map_err(|e| e.to_string())?, i32::try_from(h).map_err(|e| e.to_string())?);
            self.conn.send(Out::new(pool, 0).uint(id).int(i32::try_from(offset).map_err(|e| e.to_string())?).int(wi).int(hi).int(wi.saturating_mul(4)).uint(1)).map_err(e)?;
            self.buffers.push(Buffer { id, offset, busy: false });
        }
        self.pool = Some((pool, file, w, h));
        Ok(())
    }

    /// Show an image (it becomes the window's size). Asks for a frame event.
    pub fn present(&mut self, img: &Image) -> Result<(), String> {
        self.ensure_pool(img.w, img.h)?;
        let Some(buf) = self.buffers.iter_mut().find(|b| !b.busy) else { return Ok(()) }; // both still on screen: skip
        let bytes: Vec<u8> = img.px.iter().flat_map(|p| p.to_le_bytes()).collect();
        let (id, offset) = (buf.id, buf.offset);
        buf.busy = true;
        if let Some((_, file, _, _)) = &self.pool {
            file.write_all_at(&bytes, offset).map_err(|e| e.to_string())?;
        }
        let e = |e: wayland_wire::WireError| e.to_string();
        let cb = self.alloc();
        self.conn.send(Out::new(SURFACE, 1).object(id).int(0).int(0)).map_err(e)?;
        self.conn.send(Out::new(SURFACE, 9).int(0).int(0).int(i32::MAX).int(i32::MAX)).map_err(e)?;
        self.conn.send(Out::new(SURFACE, 3).uint(cb)).map_err(e)?;
        self.conn.send(Out::new(SURFACE, 6)).map_err(e)?;
        self.conn.flush().map_err(e)?;
        self.frame_pending = Some(cb);
        self.width = img.w;
        self.height = img.h;
        Ok(())
    }
}
