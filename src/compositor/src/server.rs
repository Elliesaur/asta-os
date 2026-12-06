//! The Wayland server: clients, their objects, windows and input focus.
//!
//! Supported: wl_display, wl_registry, wl_callback, wl_compositor (v4),
//! wl_surface, wl_region, wl_shm (v1, ARGB8888/XRGB8888), wl_shm_pool,
//! wl_buffer, wl_output (v2), wl_seat (v5) with wl_pointer and wl_keyboard,
//! wl_subcompositor (subsurfaces: drawn above their parent, changes applied
//! at once), xdg_wm_base (v2), xdg_surface, xdg_toplevel (maximized and
//! fullscreen included), xdg_positioner and xdg_popup (menus, tooltips),
//! zxdg_decoration_manager_v1 (always server-side: Asta draws the frames),
//! and the clipboard: wl_data_device_manager (v3; selection only, no drag
//! and drop). Anything malformed ends that client's connection, never the
//! compositor.
//!
//! The clipboard's selection is a client's data source, or the host's (the
//! SPICE agent in spice.rs: fetched from the host only when someone pastes).
//! The host's clipboard is the person's own computer's, so it crosses only on
//! the person's gesture, as browsers require one: the host's text goes only
//! to the focused window, within a moment of a key or click there; and a
//! guest copy is offered to the host only if the focused window made it,
//! just after a key or click. Programs without a window (`asta clip`) share
//! only inside the VM.
//! A data device from a version 1 manager (Asta's own programs, `asta clip`
//! among them, which has no window) hears the selection at once and at every
//! change. Newer ones (other toolkits) hear it when their window has the
//! keyboard, as on other compositors: Qt crashes on one that arrives while
//! it is still starting.
//!
//! Client pixels are copied out of their shared memory with pread, never
//! mapped: a client that shrinks its file can't crash us (no SIGBUS).

use crate::display::Rect;
use crate::render::{Canvas, TITLE_H};
use crate::wm::{Part, Policy, EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::time::Instant;
use wayland_wire::{Connection, Message, Out, WireError};

/// A pool is the client's own file, read from and never mapped or copied
/// whole, so its size costs nothing here (foot makes very large ones).
const MAX_POOL: i64 = i32::MAX as i64;
const MAX_SIZE: i32 = 8192;
const MAX_OBJECTS: usize = 10_000;
/// Most pixels one client's surfaces may hold together (64 MB: two 4K
/// windows), and all clients together (192 MB), so no client, or crowd of
/// clients, can make the compositor run out of memory.
const MAX_CLIENT_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_PIXELS: u64 = 48 * 1024 * 1024;

#[derive(Clone)]
enum Obj {
    Display,
    Registry,
    Compositor,
    Surface,
    Region,
    Shm,
    Pool { file: Rc<File>, size: i64 },
    Buffer { file: Rc<File>, offset: i64, width: i32, height: i32, stride: i32, format: u32 },
    Output,
    Seat,
    Pointer,
    Keyboard,
    WmBase,
    XdgSurface { surface: u32 },
    Toplevel { surface: u32 },
    Positioner,
    Popup { surface: u32 },
    Subcompositor,
    Subsurface { surface: u32 },
    DecorationManager,
    Decoration,
    Callback,
    DataDeviceManager,
    DataSource,
    DataDevice,
    /// An offer of the selection that was current at `generation`.
    DataOffer { generation: u64 },
}

/// Text types we offer and accept, best first.
pub const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];

/// Who holds the clipboard.
#[derive(Clone, PartialEq, Eq)]
enum Selection {
    None,
    /// A client's wl_data_source.
    Client { cid: u64, source: u32 },
    /// The host (through SPICE), with text.
    Host,
}

/// What the compositor needs to tell the host's clipboard (the SPICE agent).
#[derive(Debug, PartialEq, Eq)]
pub enum ToHost {
    /// A guest app copied text: offer it to the host.
    Grab,
    /// The guest's clipboard is empty again.
    Release,
    /// A guest app is pasting the host's text: ask the host for it.
    Request,
}

/// Server-side object ids start here (wl_display's rule).
const SERVER_IDS: u32 = 0xff00_0000;

/// What an xdg_positioner says about where a popup goes.
#[derive(Clone, Copy, Default)]
struct Positioner {
    size: (i32, i32),
    anchor_rect: (i32, i32, i32, i32),
    anchor: u32,
    gravity: u32,
    offset: (i32, i32),
}

impl Positioner {
    /// The popup's top-left, relative to its parent's window geometry.
    fn place(&self) -> (i32, i32) {
        let (ax, ay, aw, ah) = self.anchor_rect;
        // Enum values: 1 top, 2 bottom, 3 left, 4 right, 5 top-left,
        // 6 bottom-left, 7 top-right, 8 bottom-right; 0 is the middle.
        let left = |v: u32| matches!(v, 3 | 5 | 6);
        let right = |v: u32| matches!(v, 4 | 7 | 8);
        let top = |v: u32| matches!(v, 1 | 5 | 7);
        let bottom = |v: u32| matches!(v, 2 | 6 | 8);
        let px = if left(self.anchor) { ax } else if right(self.anchor) { ax.saturating_add(aw) } else { ax.saturating_add(aw / 2) };
        let py = if top(self.anchor) { ay } else if bottom(self.anchor) { ay.saturating_add(ah) } else { ay.saturating_add(ah / 2) };
        let (w, h) = self.size;
        let x = if left(self.gravity) { px.saturating_sub(w) } else if right(self.gravity) { px } else { px.saturating_sub(w / 2) };
        let y = if top(self.gravity) { py.saturating_sub(h) } else if bottom(self.gravity) { py } else { py.saturating_sub(h / 2) };
        (x.saturating_add(self.offset.0), y.saturating_add(self.offset.1))
    }
}

/// A popup (a menu, a tooltip): a surface placed relative to its parent.
struct Popup {
    client: u64,
    surface: u32,
    parent: u32,
    object: u32,
    /// Relative to the parent's window geometry.
    x: i32,
    y: i32,
    /// It asked for the pointer: a click anywhere else dismisses it.
    grab: bool,
    mapped: bool,
}

/// How a window fills the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Normal,
    /// The whole screen under its title bar.
    Maximized,
    /// The whole screen, no frame.
    Fullscreen,
    /// Snapped to the left or right half of the screen.
    Left,
    Right,
}

/// How deep subsurfaces and popups may nest.
const MAX_DEPTH: u32 = 16;

#[derive(Default)]
struct SurfaceState {
    pending_buffer: Option<Option<u32>>,
    pixels: Vec<u32>,
    width: u32,
    height: u32,
    opaque: bool,
    frames_pending: Vec<u32>,
    frames: Vec<u32>,
    toplevel: Option<u32>,
    xdg_surface: Option<u32>,
    /// A subsurface's parent, and where it sits in it.
    parent: Option<u32>,
    sub_pos: (i32, i32),
    /// Subsurfaces, bottom to top (all above this surface).
    children: Vec<u32>,
    /// xdg_surface.set_window_geometry: the part that is the window
    /// (popups are placed relative to it).
    geometry: Option<(i32, i32, i32, i32)>,
    /// wl_surface.set_input_region: where the pointer counts as being on
    /// this surface (None: all of it). Firefox draws its page on a
    /// subsurface with an empty one, so input goes to the window under it.
    input: Option<Vec<(i32, i32, i32, i32)>>,
}

pub struct Client {
    conn: Connection,
    objects: HashMap<u32, Obj>,
    surfaces: HashMap<u32, SurfaceState>,
    pointers: Vec<u32>,
    keyboards: Vec<u32>,
    outputs: Vec<u32>,
    data_devices: Vec<u32>,
    /// Each data source's MIME types.
    sources: HashMap<u32, Vec<String>>,
    positioners: HashMap<u32, Positioner>,
    /// Each wl_region's rectangles (what was added; subtractions are ignored).
    regions: HashMap<u32, Vec<(i32, i32, i32, i32)>>,
    /// The version each seat, pointer, keyboard and output was bound at:
    /// later events must not reach an older one.
    versions: HashMap<u32, u32>,
    next_server_id: u32,
    alive: bool,
}

/// A mapped top-level window.
pub struct Window {
    pub client: u64,
    pub surface: u32,
    pub toplevel: u32,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub mapped: bool,
    /// The client's size limits (xdg_toplevel.set_min_size/set_max_size; 0: none).
    pub min: (i32, i32),
    pub max: (i32, i32),
    pub app_id: String,
    pub mode: Mode,
    /// Where it was and how big, before it filled the screen.
    restore: (i32, i32, i32, i32),
    /// It asked for its frame to be drawn here (xdg-decoration).
    ssd: bool,
    /// The size last asked of it while it fills the screen or half of it.
    filled: (i32, i32),
}

/// A window being resized: which edges, and where the window and the
/// pointer were when it started. Windows are named by (client, surface), so
/// windows coming and going during the grab can't redirect it.
struct Resize {
    client: u64,
    surface: u32,
    edges: u32,
    pointer: (f64, f64),
    start: (i32, i32, i32, i32),
    /// The size last asked of the client.
    asked: (i32, i32),
}

/// xdg_toplevel states.
const STATE_MAXIMIZED: u32 = 1;
const STATE_FULLSCREEN: u32 = 2;
const STATE_RESIZING: u32 = 3;
const STATE_ACTIVATED: u32 = 4;
const STATE_TILED_LEFT: u32 = 5;
const STATE_TILED_RIGHT: u32 = 6;
const STATE_TILED_TOP: u32 = 7;
const STATE_TILED_BOTTOM: u32 = 8;

pub struct Server {
    pub clients: HashMap<u64, Client>,
    next_client: u64,
    pub windows: Vec<Window>, // bottom to top
    popups: Vec<Popup>,       // bottom to top, above every window
    /// The last press on a title bar (a second one soon after maximizes).
    title_click: Option<(u64, u32, Instant)>,
    pub damage: Rect,
    serial: u32,
    started: Instant,
    pub screen_w: u32,
    pub screen_h: u32,
    refresh: u32,
    pub pointer: (f64, f64),
    pointer_focus: Option<(u64, u32)>,
    keyboard_focus: Option<(u64, u32)>,
    /// A window moved by its title bar: (client, surface, pointer offset).
    dragging: Option<(u64, u32, f64, f64)>,
    /// Where the pointer was when that drag began (a snapped window comes
    /// loose only once it has been pulled a little way).
    drag_from: (f64, f64),
    /// Where the dragged window would snap if let go now (drawn as an outline).
    snap: Option<Mode>,
    resizing: Option<Resize>,
    /// How many mouse buttons are down (a client may only start a move or
    /// resize while one is).
    buttons: u32,
    modifiers: u32,
    policy: Policy,
    selection: Selection,
    generation: u64,
    /// Pipes of guest apps waiting for the host's text.
    pub host_waiting: Vec<std::os::fd::OwnedFd>,
    /// When the person last pressed a key or button (real input, or SPICE's).
    last_input: Option<Instant>,
    /// The guest selection offered to the host (a gesture made it), if any.
    offered_to_host: Option<(u64, u32)>,
    /// Messages for the SPICE agent to send to the host.
    pub to_host: Vec<ToHost>,
}

const GLOBALS: &[(u32, &str, u32)] = &[(1, "wl_compositor", 4), (2, "wl_shm", 1), (3, "wl_seat", 5), (4, "wl_output", 2), (5, "xdg_wm_base", 2), (6, "wl_data_device_manager", 3), (7, "wl_subcompositor", 1), (8, "zxdg_decoration_manager_v1", 1)];

fn err(code: u32, msg: &str) -> WireError {
    WireError::Io(format!("protocol error {}: {}", code, msg))
}

impl Server {
    pub fn new(screen_w: u32, screen_h: u32, refresh: u32) -> Server {
        Server {
            clients: HashMap::new(),
            next_client: 1,
            windows: Vec::new(),
            popups: Vec::new(),
            title_click: None,
            damage: Rect { x: 0, y: 0, w: screen_w, h: screen_h },
            serial: 1,
            started: Instant::now(),
            screen_w,
            screen_h,
            refresh,
            pointer: (f64::from(screen_w) / 2.0, f64::from(screen_h) / 2.0),
            pointer_focus: None,
            keyboard_focus: None,
            dragging: None,
            drag_from: (0.0, 0.0),
            snap: None,
            resizing: None,
            buttons: 0,
            modifiers: 0,
            policy: Policy::default(),
            selection: Selection::None,
            generation: 0,
            host_waiting: Vec::new(),
            last_input: None,
            offered_to_host: None,
            to_host: Vec::new(),
        }
    }

    fn serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    fn time(&self) -> u32 {
        u32::try_from(self.started.elapsed().as_millis() & 0xffff_ffff).unwrap_or(0)
    }

    pub fn add_client(&mut self, stream: UnixStream) -> u64 {
        let id = self.next_client;
        self.next_client = self.next_client.wrapping_add(1);
        let mut objects = HashMap::new();
        objects.insert(1, Obj::Display);
        self.clients.insert(id, Client { conn: Connection::new(stream), objects, surfaces: HashMap::new(), pointers: Vec::new(), keyboards: Vec::new(), outputs: Vec::new(), data_devices: Vec::new(), sources: HashMap::new(), positioners: HashMap::new(), regions: HashMap::new(), versions: HashMap::new(), next_server_id: SERVER_IDS, alive: true });
        id
    }

    pub fn client_stream(&self, id: u64) -> Option<&UnixStream> {
        self.clients.get(&id).map(|c| &c.conn.stream)
    }

    /// True if the client has output waiting for it to read.
    pub fn client_pending(&self, id: u64) -> bool {
        self.clients.get(&id).is_some_and(|c| c.conn.pending())
    }

    /// Read and handle everything a client sent. Errors end the client.
    pub fn readable(&mut self, cid: u64) {
        let result = (|| -> Result<(), WireError> {
            let open = self.clients.get_mut(&cid).ok_or(WireError::Truncated)?.conn.fill()?;
            if !open {
                return Err(WireError::Io("closed".into()));
            }
            loop {
                let msg = match self.clients.get_mut(&cid) {
                    Some(c) => c.conn.next_message()?,
                    None => return Ok(()),
                };
                let Some(msg) = msg else { break };
                self.request(cid, msg)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            if !matches!(&e, WireError::Io(m) if m == "closed") {
                eprintln!("asta-compositor: client {}: {}", cid, e);
                if let Some(c) = self.clients.get_mut(&cid) {
                    let _ = c.conn.send(Out::new(1, 0).object(1).uint(1).string(&e.to_string()));
                }
            }
            self.remove_client(cid);
        }
        if self.clients.get(&cid).is_some_and(|c| !c.alive) {
            self.remove_client(cid);
        }
        self.flush(cid);
    }

    pub fn flush(&mut self, cid: u64) {
        let failed = self.clients.get_mut(&cid).map(|c| c.conn.flush().is_err()).unwrap_or(false);
        if failed {
            self.remove_client(cid);
        }
    }

    /// Flush every client, and drop any that broke the protocol or whose
    /// output queue overflowed (it stopped reading).
    pub fn flush_all(&mut self) {
        let dead: Vec<u64> = self.clients.iter().filter(|(_, c)| !c.alive).map(|(id, _)| *id).collect();
        for id in dead {
            eprintln!("asta-compositor: client {}: stopped reading; disconnected", id);
            self.remove_client(id);
        }
        let ids: Vec<u64> = self.clients.keys().copied().collect();
        for id in ids {
            self.flush(id);
        }
    }

    fn surface_pixels(&self) -> u64 {
        self.clients.values().flat_map(|c| c.surfaces.values()).map(|s| u64::from(s.width).saturating_mul(u64::from(s.height))).sum()
    }

    pub fn remove_client(&mut self, cid: u64) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.alive = false;
        }
        self.clients.remove(&cid);
        let before = self.windows.len();
        let bounds: Vec<Rect> = self.windows.iter().filter(|w| w.client == cid).map(|w| self.bounds_of(w)).collect();
        for b in bounds {
            self.damage = self.damage.union(b);
        }
        self.windows.retain(|w| w.client != cid);
        if self.popups.iter().any(|p| p.client == cid) {
            self.popups.retain(|p| p.client != cid);
            self.damage_all();
        }
        if self.windows.len() != before {
            self.focus_top();
        }
        if self.pointer_focus.is_some_and(|(c, _)| c == cid) {
            self.pointer_focus = None;
        }
        if matches!(self.selection, Selection::Client { cid: c, .. } if c == cid) {
            self.set_selection(Selection::None);
        }
    }

    fn send(&mut self, cid: u64, msg: Out) {
        if let Some(c) = self.clients.get_mut(&cid) {
            if c.conn.send(msg).is_err() {
                c.alive = false;
            }
        }
    }

    fn new_object(&mut self, cid: u64, id: u32, obj: Obj) -> Result<(), WireError> {
        let c = self.clients.get_mut(&cid).ok_or(WireError::Truncated)?;
        if id == 0 || c.objects.contains_key(&id) {
            return Err(err(0, "bad or reused object id"));
        }
        if c.objects.len() >= MAX_OBJECTS {
            return Err(err(2, "too many objects"));
        }
        c.objects.insert(id, obj);
        Ok(())
    }

    fn destroy(&mut self, cid: u64, id: u32) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.objects.remove(&id);
            if id < SERVER_IDS {
                let _ = c.conn.send(Out::new(1, 1).uint(id)); // wl_display.delete_id (client ids only)
            }
        }
    }

    fn request(&mut self, cid: u64, mut m: Message) -> Result<(), WireError> {
        let obj = self.clients.get(&cid).and_then(|c| c.objects.get(&m.object)).cloned().ok_or_else(|| err(0, "unknown object"))?;
        match (obj, m.opcode) {
            (Obj::Display, 0) => {
                // sync: a callback that's done at once.
                let cb = m.uint()?;
                let serial = self.serial();
                self.send(cid, Out::new(cb, 0).uint(serial));
                if let Some(c) = self.clients.get_mut(&cid) {
                    let _ = c.conn.send(Out::new(1, 1).uint(cb));
                }
            }
            (Obj::Display, 1) => {
                let reg = m.uint()?;
                self.new_object(cid, reg, Obj::Registry)?;
                for (name, iface, version) in GLOBALS {
                    self.send(cid, Out::new(reg, 0).uint(*name).string(iface).uint(*version));
                }
            }
            (Obj::Registry, 0) => {
                let name = m.uint()?;
                let iface = m.string()?.unwrap_or_default();
                let version = m.uint()?;
                let id = m.uint()?;
                let (_, gname, gver) = GLOBALS.iter().find(|(n, _, _)| *n == name).ok_or_else(|| err(0, "no such global"))?;
                if iface != *gname || version == 0 || version > *gver {
                    return Err(err(0, "bad bind"));
                }
                self.bind(cid, name, id, version)?;
            }
            (Obj::Compositor, 0) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Surface)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.surfaces.insert(id, SurfaceState::default());
                }
            }
            (Obj::Compositor, 1) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Region)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.regions.insert(id, Vec::new());
                }
            }
            (Obj::Surface, op) => self.surface_request(cid, m.object, op, &mut m)?,
            (Obj::Region, 0) => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.regions.remove(&m.object);
                }
                self.destroy(cid, m.object);
            }
            (Obj::Region, 1) => {
                let r = (m.int()?, m.int()?, m.int()?, m.int()?);
                if let Some(rects) = self.clients.get_mut(&cid).and_then(|c| c.regions.get_mut(&m.object)) {
                    if rects.len() < 256 {
                        rects.push(r);
                    }
                }
            }
            (Obj::Region, _) => {}
            (Obj::Shm, 0) => {
                let id = m.uint()?;
                let fd = self.clients.get_mut(&cid).ok_or(WireError::Truncated)?.conn.take_fd()?;
                let size = i64::from(m.int()?);
                if !(1..=MAX_POOL).contains(&size) {
                    return Err(err(2, "bad pool size"));
                }
                self.new_object(cid, id, Obj::Pool { file: Rc::new(File::from(fd)), size })?;
            }
            (Obj::Pool { file, size }, 0) => {
                let id = m.uint()?;
                let (offset, width, height, stride, format) = (i64::from(m.int()?), m.int()?, m.int()?, m.int()?, m.uint()?);
                let fits = width > 0 && height > 0 && width <= MAX_SIZE && height <= MAX_SIZE && offset >= 0 && i64::from(stride) >= i64::from(width).saturating_mul(4) && offset.saturating_add(i64::from(stride).saturating_mul(i64::from(height))) <= size;
                if !fits {
                    return Err(err(2, "buffer doesn't fit its pool"));
                }
                if format > 1 {
                    return Err(err(1, "unsupported format"));
                }
                self.new_object(cid, id, Obj::Buffer { file, offset, width, height, stride, format })?;
            }
            (Obj::Pool { .. }, 1) => self.destroy(cid, m.object),
            (Obj::Pool { file, size }, 2) => {
                let new = i64::from(m.int()?);
                if new < size || new > MAX_POOL {
                    return Err(err(2, "pools can only grow"));
                }
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.objects.insert(m.object, Obj::Pool { file, size: new });
                }
            }
            (Obj::Buffer { .. }, 0) => self.destroy(cid, m.object),
            (Obj::Output, 0) => self.destroy(cid, m.object),
            (Obj::Seat, 0) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Pointer)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.pointers.push(id);
                    let v = c.versions.get(&m.object).copied().unwrap_or(1);
                    c.versions.insert(id, v);
                }
            }
            (Obj::Seat, 1) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Keyboard)?;
                let mut seat_version = 1;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.keyboards.push(id);
                    seat_version = c.versions.get(&m.object).copied().unwrap_or(1);
                }
                // Asta's apps read evdev key codes directly (no keymap). Apps
                // from other distributions want an XKB keymap: if one has been
                // provided (e.g. compiled in a world with xkbcli), send it.
                let fd = asta_sys::drm::memfd("keymap").map_err(|e| WireError::Io(e.to_string()))?;
                let keymap = std::fs::read("/persist/asta/xkb.keymap").ok().filter(|k| !k.is_empty() && k.len() < 1024 * 1024);
                let (format, size) = match &keymap {
                    Some(k) => {
                        use std::io::Write;
                        let mut f = std::fs::File::from(fd.try_clone().map_err(|e| WireError::Io(e.to_string()))?);
                        f.write_all(k).and_then(|()| f.write_all(&[0])).map_err(|e| WireError::Io(e.to_string()))?;
                        (1u32, u32::try_from(k.len().saturating_add(1)).unwrap_or(0))
                    }
                    None => (0, 0),
                };
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.conn.send_with_fd(Out::new(id, 0).uint(format).uint(size), fd)?;
                    if seat_version >= 4 {
                        let _ = c.conn.send(Out::new(id, 5).int(25).int(500)); // repeat_info
                    }
                }
            }
            (Obj::Seat, 2) => return Err(err(0, "no touch")),
            (Obj::Seat, 3) | (Obj::Pointer, 1) | (Obj::Keyboard, 0) => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.pointers.retain(|p| *p != m.object);
                    c.keyboards.retain(|k| *k != m.object);
                }
                self.destroy(cid, m.object);
            }
            (Obj::Pointer, 0) => {} // set_cursor: we always draw our own
            (Obj::WmBase, 0) => self.destroy(cid, m.object),
            (Obj::WmBase, 1) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Positioner)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.positioners.insert(id, Positioner::default());
                }
            }
            (Obj::WmBase, 2) => {
                let id = m.uint()?;
                let surface = m.object()?;
                let has = self.clients.get(&cid).is_some_and(|c| c.surfaces.contains_key(&surface));
                if !has {
                    return Err(err(0, "no such surface"));
                }
                self.new_object(cid, id, Obj::XdgSurface { surface })?;
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&surface)) {
                    s.xdg_surface = Some(id);
                }
            }
            (Obj::WmBase, 3) => {} // pong
            (Obj::Positioner, 0) => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.positioners.remove(&m.object);
                }
                self.destroy(cid, m.object);
            }
            (Obj::Positioner, op) => {
                let lim = |v: i32| v.clamp(-MAX_SIZE, MAX_SIZE);
                let mut p = self.clients.get(&cid).and_then(|c| c.positioners.get(&m.object)).copied().unwrap_or_default();
                match op {
                    1 => p.size = (lim(m.int()?).max(1), lim(m.int()?).max(1)),
                    2 => p.anchor_rect = (lim(m.int()?), lim(m.int()?), lim(m.int()?).max(0), lim(m.int()?).max(0)),
                    3 => p.anchor = m.uint()?,
                    4 => p.gravity = m.uint()?,
                    6 => p.offset = (lim(m.int()?), lim(m.int()?)),
                    _ => {} // constraint adjustment: popups always slide onto the screen
                }
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.positioners.insert(m.object, p);
                }
            }
            (Obj::XdgSurface { surface }, 0) => {
                self.remove_popups_of(cid, surface);
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&surface)) {
                    s.xdg_surface = None;
                    s.geometry = None;
                }
                self.destroy(cid, m.object);
            }
            (Obj::XdgSurface { surface }, 1) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::Toplevel { surface })?;
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&surface)) {
                    s.toplevel = Some(id);
                }
                let (x, y) = self.policy.place((self.screen_w, self.screen_h));
                self.windows.push(Window { client: cid, surface, toplevel: id, title: String::new(), x, y, mapped: false, min: (0, 0), max: (0, 0), app_id: String::new(), mode: Mode::Normal, restore: (0, 0, 0, 0), ssd: false, filled: (0, 0) });
                // Let the client choose its size; then ask it to show.
                let serial = self.serial();
                self.send(cid, Out::new(id, 0).int(0).int(0).array(&[]));
                self.send(cid, Out::new(m.object, 0).uint(serial));
            }
            (Obj::XdgSurface { surface }, 2) => {
                let (id, parent, positioner) = (m.uint()?, m.object()?, m.object()?);
                let parent = match self.clients.get(&cid).and_then(|c| c.objects.get(&parent)) {
                    Some(Obj::XdgSurface { surface }) => *surface,
                    _ => return Err(err(0, "a popup needs a parent xdg_surface")),
                };
                let p = self.clients.get(&cid).and_then(|c| c.positioners.get(&positioner)).copied().ok_or_else(|| err(0, "no such positioner"))?;
                if self.popups.iter().filter(|q| q.client == cid).count() >= 32 {
                    return Err(err(2, "too many popups"));
                }
                self.new_object(cid, id, Obj::Popup { surface })?;
                let (mut x, mut y) = p.place();
                // Slide it onto the screen where its parent is known.
                if let Some((ox, oy)) = self.geometry_origin(cid, parent) {
                    let (sw, sh) = (i32::try_from(self.screen_w).unwrap_or(i32::MAX), i32::try_from(self.screen_h).unwrap_or(i32::MAX));
                    let fit = |at: i32, size: i32, room: i32| at.min(room.saturating_sub(size)).max(0);
                    x = fit(ox.saturating_add(x), p.size.0, sw).saturating_sub(ox);
                    y = fit(oy.saturating_add(y), p.size.1, sh).saturating_sub(oy);
                }
                self.popups.push(Popup { client: cid, surface, parent, object: id, x, y, grab: false, mapped: false });
                let serial = self.serial();
                self.send(cid, Out::new(id, 0).int(x).int(y).int(p.size.0).int(p.size.1));
                self.send(cid, Out::new(m.object, 0).uint(serial));
            }
            (Obj::XdgSurface { surface }, 3) => {
                let g = (m.int()?.clamp(-MAX_SIZE, MAX_SIZE), m.int()?.clamp(-MAX_SIZE, MAX_SIZE), m.int()?.clamp(1, MAX_SIZE), m.int()?.clamp(1, MAX_SIZE));
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&surface)) {
                    s.geometry = Some(g);
                }
            }
            (Obj::XdgSurface { .. }, _) => {} // ack_configure
            (Obj::Popup { surface }, 0) => {
                self.remove_popups_of(cid, surface);
                self.popups.retain(|p| !(p.client == cid && p.surface == surface));
                self.damage_all();
                self.destroy(cid, m.object);
            }
            (Obj::Popup { surface }, 1) => {
                if let Some(p) = self.popups.iter_mut().find(|p| p.client == cid && p.surface == surface) {
                    p.grab = true;
                }
            }
            (Obj::Popup { .. }, _) => {}
            (Obj::Subcompositor, 0) => self.destroy(cid, m.object),
            (Obj::Subcompositor, 1) => {
                let (id, surface, parent) = (m.uint()?, m.object()?, m.object()?);
                let c = self.clients.get(&cid).ok_or(WireError::Truncated)?;
                let (Some(s), true) = (c.surfaces.get(&surface), c.surfaces.contains_key(&parent)) else { return Err(err(0, "no such surface")) };
                if s.parent.is_some() || s.toplevel.is_some() || s.xdg_surface.is_some() {
                    return Err(err(0, "the surface already has a role"));
                }
                // The parent's own parents must not lead back to this surface.
                let (mut up, mut depth) = (Some(parent), 0u32);
                while let Some(at) = up {
                    if at == surface || depth > MAX_DEPTH {
                        return Err(err(0, "a subsurface can't be its own ancestor"));
                    }
                    up = c.surfaces.get(&at).and_then(|s| s.parent);
                    depth = depth.saturating_add(1);
                }
                self.new_object(cid, id, Obj::Subsurface { surface })?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    if let Some(p) = c.surfaces.get_mut(&parent) {
                        if p.children.len() >= 64 {
                            return Err(err(2, "too many subsurfaces"));
                        }
                        p.children.push(surface);
                    }
                    if let Some(s) = c.surfaces.get_mut(&surface) {
                        s.parent = Some(parent);
                    }
                }
            }
            (Obj::Subsurface { surface }, 0) => {
                self.detach_subsurface(cid, surface);
                self.destroy(cid, m.object);
            }
            (Obj::Subsurface { surface }, 1) => {
                let pos = (m.int()?.clamp(-MAX_SIZE, MAX_SIZE), m.int()?.clamp(-MAX_SIZE, MAX_SIZE));
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&surface)) {
                    s.sub_pos = pos;
                }
                self.damage_all();
            }
            (Obj::Subsurface { surface }, 2) | (Obj::Subsurface { surface }, 3) => {
                // place_above / place_below a sibling (or the parent: the
                // bottom of the stack, which is still above the parent here).
                let sibling = m.object()?;
                let above = m.opcode == 2;
                let parent = self.clients.get(&cid).and_then(|c| c.surfaces.get(&surface)).and_then(|s| s.parent);
                if let Some(kids) = parent.and_then(|p| self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&p))).map(|p| &mut p.children) {
                    kids.retain(|k| *k != surface);
                    let at = match kids.iter().position(|k| *k == sibling) {
                        Some(i) if above => i.saturating_add(1),
                        Some(i) => i,
                        None => 0,
                    };
                    kids.insert(at.min(kids.len()), surface);
                }
                self.damage_all();
            }
            (Obj::Subsurface { .. }, _) => {} // set_sync, set_desync: changes always apply at once
            (Obj::DecorationManager, 0) | (Obj::Decoration, 0) => self.destroy(cid, m.object),
            (Obj::DecorationManager, 1) => {
                let (id, toplevel) = (m.uint()?, m.object()?);
                self.new_object(cid, id, Obj::Decoration)?;
                if let Some(Obj::Toplevel { surface }) = self.clients.get(&cid).and_then(|c| c.objects.get(&toplevel)).cloned() {
                    if let Some(w) = self.windows.iter_mut().find(|w| w.client == cid && w.surface == surface) {
                        w.ssd = true;
                    }
                }
                self.send(cid, Out::new(id, 0).uint(2)); // configure: server-side
            }
            (Obj::Decoration, _) => self.send(cid, Out::new(m.object, 0).uint(2)),
            (Obj::Toplevel { surface }, 0) => {
                self.unmap(cid, surface);
                self.destroy(cid, m.object);
            }
            (Obj::Toplevel { surface }, 2) => {
                let title: String = m.string()?.unwrap_or_default().chars().take(200).collect();
                if let Some(w) = self.windows.iter_mut().find(|w| w.client == cid && w.surface == surface) {
                    w.title = title;
                }
            }
            // move(seat, serial) and resize(seat, serial, edges): a client
            // with its own decorations asks to start a grab. Only while a
            // button is down, and only for a mapped window.
            (Obj::Toplevel { surface }, 5) | (Obj::Toplevel { surface }, 6) => {
                let resize = m.opcode == 6;
                let (_seat, _serial) = (m.object()?, m.uint()?);
                let edges = if resize { m.uint()? } else { 0 };
                let (vertical, horizontal) = (EDGE_TOP | EDGE_BOTTOM, EDGE_LEFT | EDGE_RIGHT);
                let valid = (edges & !(vertical | horizontal)) == 0 && (edges & vertical) != vertical && (edges & horizontal) != horizontal;
                let grabbing = self.dragging.is_some() || self.resizing.is_some();
                let Some(w) = self.windows.iter().find(|w| w.client == cid && w.surface == surface && w.mapped) else { return Ok(()) };
                if self.buttons == 0 || grabbing || !valid || resize && (edges == 0 || w.mode != Mode::Normal) {
                    return Ok(());
                }
                let (wx, wy) = (w.x, w.y);
                self.pointer_leave();
                if resize {
                    self.start_resize(cid, surface, edges);
                } else {
                    self.dragging = Some((cid, surface, self.pointer.0 - f64::from(wx), self.pointer.1 - f64::from(wy)));
                    self.drag_from = self.pointer;
                }
            }
            (Obj::Toplevel { surface }, 7) | (Obj::Toplevel { surface }, 8) => {
                let (w, h) = (m.int()?.clamp(0, 16384), m.int()?.clamp(0, 16384));
                if let Some(win) = self.windows.iter_mut().find(|win| win.client == cid && win.surface == surface) {
                    if m.opcode == 7 {
                        win.max = (w, h);
                    } else {
                        win.min = (w, h);
                    }
                }
            }
            (Obj::Toplevel { surface }, 3) => {
                let app_id: String = m.string()?.unwrap_or_default().chars().take(200).collect();
                if let Some(w) = self.windows.iter_mut().find(|w| w.client == cid && w.surface == surface) {
                    w.app_id = app_id;
                }
            }
            (Obj::Toplevel { surface }, 9) => self.set_mode(cid, surface, Mode::Maximized),
            (Obj::Toplevel { surface }, 11) => self.set_mode(cid, surface, Mode::Fullscreen),
            (Obj::Toplevel { surface }, 10) | (Obj::Toplevel { surface }, 12) => self.set_mode(cid, surface, Mode::Normal),
            (Obj::Toplevel { .. }, _) => {} // parent, window menu, minimize: not yet
            (Obj::DataDeviceManager, 0) => {
                let id = m.uint()?;
                self.new_object(cid, id, Obj::DataSource)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.sources.insert(id, Vec::new());
                }
            }
            (Obj::DataDeviceManager, 1) => {
                let id = m.uint()?;
                let _seat = m.object()?;
                self.new_object(cid, id, Obj::DataDevice)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    if c.data_devices.len() >= 16 {
                        return Err(err(2, "too many data devices"));
                    }
                    c.data_devices.push(id);
                    let v = c.versions.get(&m.object).copied().unwrap_or(1);
                    c.versions.insert(id, v);
                }
                self.offer_selection(cid, Some(id));
            }
            (Obj::DataSource, 0) => {
                let mime: String = m.string()?.unwrap_or_default().chars().take(200).collect();
                if let Some(types) = self.clients.get_mut(&cid).and_then(|c| c.sources.get_mut(&m.object)) {
                    if types.len() < 32 && !types.contains(&mime) {
                        types.push(mime);
                    }
                }
            }
            (Obj::DataSource, 1) => {
                if self.selection == (Selection::Client { cid, source: m.object }) {
                    self.set_selection(Selection::None);
                }
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.sources.remove(&m.object);
                }
                self.destroy(cid, m.object);
            }
            (Obj::DataSource, _) => {} // set_actions: drag and drop only
            (Obj::DataDevice, 0) => {
                // start_drag: no drag and drop; tell the source it's over.
                let source = m.object()?;
                if source != 0 {
                    self.send(cid, Out::new(source, 2)); // cancelled
                }
            }
            (Obj::DataDevice, 1) => {
                let source = m.object()?;
                let _serial = m.uint()?;
                if source == 0 {
                    if matches!(self.selection, Selection::Client { cid: c, .. } if c == cid) {
                        self.set_selection(Selection::None);
                    }
                } else {
                    let ok = self.clients.get(&cid).is_some_and(|c| c.sources.contains_key(&source));
                    if !ok {
                        return Err(err(0, "set_selection with something that isn't a data source"));
                    }
                    self.set_selection(Selection::Client { cid, source });
                }
            }
            (Obj::DataDevice, 2) => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.data_devices.retain(|d| *d != m.object);
                }
                self.destroy(cid, m.object);
            }
            (Obj::DataDevice, _) => {}
            (Obj::DataOffer { generation }, 1) => {
                // receive(mime, fd): the fd always comes off the queue first.
                let mime = m.string()?.unwrap_or_default();
                let fd = self.clients.get_mut(&cid).ok_or(WireError::Truncated)?.conn.take_fd()?;
                if generation == self.generation {
                    self.receive(cid, &mime, fd);
                }
            }
            (Obj::DataOffer { .. }, 2) => self.destroy(cid, m.object),
            (Obj::DataOffer { .. }, _) => {} // accept, finish, set_actions
            (_, _) => return Err(err(1, "unknown request")),
        }
        Ok(())
    }

    fn bind(&mut self, cid: u64, name: u32, id: u32, version: u32) -> Result<(), WireError> {
        match name {
            1 => self.new_object(cid, id, Obj::Compositor),
            2 => {
                self.new_object(cid, id, Obj::Shm)?;
                self.send(cid, Out::new(id, 0).uint(0)); // ARGB8888
                self.send(cid, Out::new(id, 0).uint(1)); // XRGB8888
                Ok(())
            }
            3 => {
                self.new_object(cid, id, Obj::Seat)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.versions.insert(id, version);
                }
                self.send(cid, Out::new(id, 0).uint(3)); // pointer | keyboard
                if version >= 2 {
                    self.send(cid, Out::new(id, 1).string("seat0"));
                }
                Ok(())
            }
            4 => {
                self.new_object(cid, id, Obj::Output)?;
                let (w, h) = (i32::try_from(self.screen_w).unwrap_or(0), i32::try_from(self.screen_h).unwrap_or(0));
                self.send(cid, Out::new(id, 0).int(0).int(0).int(w / 4).int(h / 4).int(0).string("Asta").string("virtual display").int(0));
                self.send(cid, Out::new(id, 1).uint(3).int(w).int(h).int(i32::try_from(self.refresh.saturating_mul(1000)).unwrap_or(60_000)));
                if version >= 2 {
                    self.send(cid, Out::new(id, 3).int(1));
                    self.send(cid, Out::new(id, 2));
                }
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.outputs.push(id);
                }
                Ok(())
            }
            5 => self.new_object(cid, id, Obj::WmBase),
            6 => {
                self.new_object(cid, id, Obj::DataDeviceManager)?;
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.versions.insert(id, version);
                }
                Ok(())
            }
            7 => self.new_object(cid, id, Obj::Subcompositor),
            8 => self.new_object(cid, id, Obj::DecorationManager),
            _ => Err(err(0, "no such global")),
        }
    }

    fn surface_request(&mut self, cid: u64, sid: u32, op: u16, m: &mut Message) -> Result<(), WireError> {
        match op {
            0 => {
                self.unmap(cid, sid);
                self.remove_popups_of(cid, sid);
                self.popups.retain(|p| !(p.client == cid && p.surface == sid));
                self.detach_subsurface(cid, sid);
                if self.pointer_focus == Some((cid, sid)) {
                    self.pointer_focus = None;
                }
                if let Some(c) = self.clients.get_mut(&cid) {
                    // Its own subsurfaces lose their parent (and so the screen).
                    let kids = c.surfaces.remove(&sid).map(|s| s.children).unwrap_or_default();
                    for k in kids {
                        if let Some(s) = c.surfaces.get_mut(&k) {
                            s.parent = None;
                        }
                    }
                }
                self.damage_all();
                self.destroy(cid, sid);
            }
            1 => {
                let buffer = m.object()?;
                let (_x, _y) = (m.int()?, m.int()?);
                let s = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&sid)).ok_or_else(|| err(0, "no surface"))?;
                s.pending_buffer = Some((buffer != 0).then_some(buffer));
            }
            5 => {
                let region = m.object()?;
                let rects = if region == 0 { None } else { Some(self.clients.get(&cid).and_then(|c| c.regions.get(&region)).cloned().unwrap_or_default()) };
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&sid)) {
                    s.input = rects;
                }
            }
            2 | 9 | 4 | 7 | 8 => {} // damage (we redraw whole windows), opaque region, transform, scale
            3 => {
                let cb = m.uint()?;
                self.new_object(cid, cb, Obj::Callback)?; // only ever gets `done`
                if let Some(s) = self.clients.get_mut(&cid).and_then(|c| c.surfaces.get_mut(&sid)) {
                    if s.frames_pending.len() < 64 {
                        s.frames_pending.push(cb);
                    }
                }
            }
            6 => self.commit(cid, sid)?,
            _ => return Err(err(1, "unknown surface request")),
        }
        Ok(())
    }

    fn commit(&mut self, cid: u64, sid: u32) -> Result<(), WireError> {
        // A subsurface or popup: what it covered must be redrawn too.
        let is_window = self.windows.iter().any(|w| w.client == cid && w.surface == sid);
        if !is_window {
            if let Some(r) = self.rect_of(cid, sid) {
                self.damage = self.damage.union(r);
            }
        }
        // Where the window was: a smaller new size must uncover it.
        if let Some(b) = self.windows.iter().find(|w| w.client == cid && w.surface == sid && w.mapped).map(|w| self.bounds_of(w)) {
            self.damage = self.damage.union(b);
        }
        let all_pixels = self.surface_pixels();
        let Some(client) = self.clients.get_mut(&cid) else { return Ok(()) };
        let Some(state) = client.surfaces.get_mut(&sid) else { return Err(err(0, "no surface")) };
        let frames = std::mem::take(&mut state.frames_pending);
        state.frames.extend(frames);
        let Some(pending) = state.pending_buffer.take() else { return Ok(()) };
        let mut release = None;
        match pending {
            None => {
                state.pixels.clear();
                state.width = 0;
                state.height = 0;
            }
            Some(bid) => {
                let Some(Obj::Buffer { file, offset, width, height, stride, format }) = client.objects.get(&bid).cloned() else {
                    return Err(err(0, "attached object isn't a buffer"));
                };
                let (w, h, st) = (width.unsigned_abs(), height.unsigned_abs(), usize::try_from(stride).unwrap_or(0));
                let this = client.surfaces.get(&sid).map(|s| u64::from(s.width).saturating_mul(u64::from(s.height))).unwrap_or(0);
                let mine: u64 = client.surfaces.values().map(|s| u64::from(s.width).saturating_mul(u64::from(s.height))).sum();
                let new = u64::from(w).saturating_mul(u64::from(h));
                if mine.saturating_sub(this).saturating_add(new) > MAX_CLIENT_PIXELS {
                    return Err(err(2, "too many pixels for one client"));
                }
                if all_pixels.saturating_sub(this).saturating_add(new) > MAX_TOTAL_PIXELS {
                    return Err(err(2, "the compositor is out of room for more pixels"));
                }
                let Some(state) = client.surfaces.get_mut(&sid) else { return Err(err(0, "no surface")) };
                // Copy one row at a time, so nothing bigger than the surface is
                // ever allocated. A short read (the client shrank its file)
                // leaves zeros: harmless.
                let wu = usize::try_from(w).unwrap_or(0);
                let mut row = vec![0u8; wu.saturating_mul(4)];
                let mut pixels = Vec::with_capacity(wu.saturating_mul(usize::try_from(h).unwrap_or(0)));
                let base = offset.unsigned_abs();
                for y in 0..u64::from(h) {
                    row.fill(0);
                    let at = base.saturating_add(y.saturating_mul(u64::try_from(st).unwrap_or(0)));
                    let _ = file.read_at(&mut row, at);
                    pixels.extend(row.chunks_exact(4).map(|p| u32::from_le_bytes([p.first().copied().unwrap_or(0), p.get(1).copied().unwrap_or(0), p.get(2).copied().unwrap_or(0), p.get(3).copied().unwrap_or(0)])));
                }
                state.pixels = pixels;
                state.width = w;
                state.height = h;
                state.opaque = format == 1;
                release = Some(bid);
            }
        }
        // We copied the pixels, so the client may reuse its buffer at once.
        if let Some(bid) = release {
            self.send(cid, Out::new(bid, 0));
        }
        let first_map = self.windows.iter().position(|w| w.client == cid && w.surface == sid && !w.mapped);
        let has_content = self.clients.get(&cid).and_then(|c| c.surfaces.get(&sid)).is_some_and(|s| s.width > 0);
        if let Some(i) = first_map {
            if has_content {
                let (sw, sh) = self.windows.get(i).map(|w| self.size_of(w)).unwrap_or((0, 0));
                let (screen_w, screen_h) = (i32::try_from(self.screen_w).unwrap_or(i32::MAX), i32::try_from(self.screen_h).unwrap_or(i32::MAX));
                let own = self.windows.get(i).filter(|w| self.frameless(w)).map(|w| self.geometry_of(w));
                if let Some(w) = self.windows.get_mut(i) {
                    w.mapped = true;
                    // Fit the screen if it can: a window placed for a bigger
                    // screen moves left and up (the title bar stays visible).
                    w.x = w.x.min(screen_w.saturating_sub(sw).saturating_sub(4)).max(0);
                    w.y = w.y.min(screen_h.saturating_sub(sh).saturating_sub(4)).max(TITLE_H);
                    if let Some((gx, gy, gw, gh)) = own {
                        // Its own frame: the window proper is what must fit.
                        w.x = w.x.min(screen_w.saturating_sub(gw)).max(0).saturating_sub(gx);
                        w.y = w.y.saturating_sub(TITLE_H).min(screen_h.saturating_sub(gh)).max(0).saturating_sub(gy);
                    }
                }
                // New windows come to the front and get the keyboard.
                let w = self.windows.remove(i);
                let fill = self.policy.starts_maximized(&w.app_id, &w.title);
                self.windows.push(w);
                self.focus_top();
                if fill {
                    self.set_mode(cid, sid, Mode::Maximized);
                }
            }
        }
        if is_window {
            // Its shadow may have changed with its state: keep it in place.
            self.place_filled(cid, sid);
        }
        if first_map.is_some() && has_content {
            // The pointer may be over the new window without having moved.
            self.pointer_moved(self.pointer.0, self.pointer.1);
        }
        if !is_window {
            let mut appeared = false;
            if let Some(p) = self.popups.iter_mut().find(|p| p.client == cid && p.surface == sid) {
                appeared = has_content && !p.mapped;
                p.mapped = has_content;
            }
            if appeared {
                self.pointer_moved(self.pointer.0, self.pointer.1);
            }
            if let Some(r) = self.rect_of(cid, sid) {
                self.damage = self.damage.union(r);
            }
        }
        // Resizing by the left or top edge: the right or bottom edge stays
        // where it was, whatever size the client chose.
        if let Some(r) = self.resizing.as_ref().filter(|r| r.client == cid && r.surface == sid) {
            let (edges, (x, y, w, h)) = (r.edges, r.start);
            let size = self.windows.iter().find(|w| w.client == cid && w.surface == sid).map(|w| self.size_of(w));
            if let (Some((sw, sh)), Some(win)) = (size, self.windows.iter_mut().find(|w| w.client == cid && w.surface == sid)) {
                if edges & EDGE_LEFT != 0 {
                    win.x = x.saturating_add(w).saturating_sub(sw);
                }
                if edges & EDGE_TOP != 0 {
                    win.y = y.saturating_add(h).saturating_sub(sh).max(TITLE_H);
                }
            }
        }
        if let Some(w) = self.windows.iter().find(|w| w.client == cid && w.surface == sid) {
            let b = self.bounds_of(w);
            self.damage = self.damage.union(b);
        }
        Ok(())
    }

    fn unmap(&mut self, cid: u64, sid: u32) {
        let bounds: Vec<Rect> = self.windows.iter().filter(|w| w.client == cid && w.surface == sid).map(|w| self.bounds_of(w)).collect();
        for b in bounds {
            self.damage = self.damage.union(b);
        }
        let had = self.windows.len();
        self.windows.retain(|w| !(w.client == cid && w.surface == sid));
        if self.windows.len() != had {
            self.remove_popups_of(cid, sid);
            self.damage_all();
            if self.keyboard_focus == Some((cid, sid)) {
                self.keyboard_focus = None;
            }
            self.focus_top();
        }
    }

    fn size_of(&self, w: &Window) -> (i32, i32) {
        self.clients
            .get(&w.client)
            .and_then(|c| c.surfaces.get(&w.surface))
            .map(|s| (i32::try_from(s.width).unwrap_or(0), i32::try_from(s.height).unwrap_or(0)))
            .unwrap_or((0, 0))
    }

    fn bounds_of(&self, w: &Window) -> Rect {
        let (sw, sh) = self.size_of(w);
        self.policy.bounds(w.x, w.y, sw, sh)
    }

    /// The part of a window's surface that is the window (the rest is its
    /// own shadow): (x, y) inside the surface, and its size.
    fn geometry_of(&self, w: &Window) -> (i32, i32, i32, i32) {
        let (sw, sh) = self.size_of(w);
        self.surface(w.client, w.surface).and_then(|s| s.geometry).unwrap_or((0, 0, sw, sh))
    }

    /// A window that draws its own title bar and edges (it gave a window
    /// geometry and never asked for a frame), or is fullscreen: no frame here.
    fn frameless(&self, w: &Window) -> bool {
        w.mode == Mode::Fullscreen || !w.ssd && self.surface(w.client, w.surface).is_some_and(|s| s.geometry.is_some())
    }

    /// Put a window that fills the screen (or half) where its mode says,
    /// allowing for its own shadow around the window proper.
    fn place_filled(&mut self, cid: u64, sid: u32) {
        let Some(i) = self.windows.iter().position(|w| w.client == cid && w.surface == sid) else { return };
        let Some(w) = self.windows.get(i) else { return };
        if w.mode == Mode::Normal {
            return;
        }
        let (sw, sh) = (i32::try_from(self.screen_w).unwrap_or(i32::MAX), i32::try_from(self.screen_h).unwrap_or(i32::MAX));
        let top = if self.frameless(w) { 0 } else { TITLE_H };
        let (x, y, nw, nh) = Self::area(w.mode, sw, sh, top);
        let (gx, gy, ..) = if self.frameless(w) { self.geometry_of(w) } else { (0, 0, 0, 0) };
        let mut ask = false;
        if let Some(w) = self.windows.get_mut(i) {
            (w.x, w.y) = (x.saturating_sub(gx), y.saturating_sub(gy));
            // It turned out to draw its own frame (or not) after it was
            // asked: the room it has is different, so ask again.
            ask = w.filled != (nw, nh);
            w.filled = (nw, nh);
        }
        if ask {
            self.configure(cid, sid, nw, nh, false);
        }
    }

    fn damage_all(&mut self) {
        self.damage = Rect { x: 0, y: 0, w: self.screen_w, h: self.screen_h };
    }

    /// wl_pointer.frame, for pointers new enough to know it (seat v5).
    fn pointer_frame(&mut self, cid: u64, pointer: u32) {
        if self.clients.get(&cid).and_then(|c| c.versions.get(&pointer)).copied().unwrap_or(1) >= 5 {
            self.send(cid, Out::new(pointer, 5));
        }
    }

    fn surface(&self, cid: u64, sid: u32) -> Option<&SurfaceState> {
        self.clients.get(&cid).and_then(|c| c.surfaces.get(&sid))
    }

    /// Where a surface's top-left is on screen: a mapped window's content,
    /// a popup relative to its parent's window geometry, or a subsurface in
    /// its parent. None while it (or what it hangs from) isn't shown.
    fn origin(&self, cid: u64, sid: u32, depth: u32) -> Option<(i32, i32)> {
        if depth > MAX_DEPTH {
            return None;
        }
        if let Some(w) = self.windows.iter().find(|w| w.client == cid && w.surface == sid) {
            return w.mapped.then_some((w.x, w.y));
        }
        if let Some(p) = self.popups.iter().find(|p| p.client == cid && p.surface == sid) {
            let (gx, gy) = self.geometry_origin_at(cid, p.parent, depth.saturating_add(1))?;
            let (ox, oy) = self.surface(cid, sid).and_then(|s| s.geometry).map(|g| (g.0, g.1)).unwrap_or((0, 0));
            return Some((gx.saturating_add(p.x).saturating_sub(ox), gy.saturating_add(p.y).saturating_sub(oy)));
        }
        let s = self.surface(cid, sid)?;
        let (px, py) = self.origin(cid, s.parent?, depth.saturating_add(1))?;
        Some((px.saturating_add(s.sub_pos.0), py.saturating_add(s.sub_pos.1)))
    }

    /// Where a surface's window geometry starts on screen.
    fn geometry_origin_at(&self, cid: u64, sid: u32, depth: u32) -> Option<(i32, i32)> {
        let (x, y) = self.origin(cid, sid, depth)?;
        let (gx, gy) = self.surface(cid, sid).and_then(|s| s.geometry).map(|g| (g.0, g.1)).unwrap_or((0, 0));
        Some((x.saturating_add(gx), y.saturating_add(gy)))
    }

    fn geometry_origin(&self, cid: u64, sid: u32) -> Option<(i32, i32)> {
        self.geometry_origin_at(cid, sid, 0)
    }

    /// The screen area of a surface that isn't a window (None if not shown).
    fn rect_of(&self, cid: u64, sid: u32) -> Option<Rect> {
        let (x, y) = self.origin(cid, sid, 0)?;
        let s = self.surface(cid, sid)?;
        Some(Rect::new(x, y, i32::try_from(s.width).unwrap_or(0), i32::try_from(s.height).unwrap_or(0)))
    }

    /// Take a subsurface out of its parent.
    fn detach_subsurface(&mut self, cid: u64, sid: u32) {
        if let Some(r) = self.rect_of(cid, sid) {
            self.damage = self.damage.union(r);
        }
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let parent = c.surfaces.get_mut(&sid).and_then(|s| s.parent.take());
        if let Some(p) = parent.and_then(|p| c.surfaces.get_mut(&p)) {
            p.children.retain(|k| *k != sid);
        }
    }

    /// Remove the popups hanging from a surface (and theirs), telling the client.
    fn remove_popups_of(&mut self, cid: u64, parent: u32) {
        let mut gone = vec![parent];
        let mut depth = 0u32;
        while depth <= MAX_DEPTH {
            let more: Vec<u32> = self.popups.iter().filter(|p| p.client == cid && gone.contains(&p.parent) && !gone.contains(&p.surface)).map(|p| p.surface).collect();
            if more.is_empty() {
                break;
            }
            gone.extend(more);
            depth = depth.saturating_add(1);
        }
        let done: Vec<u32> = self.popups.iter().rev().filter(|p| p.client == cid && gone.contains(&p.parent)).map(|p| p.object).collect();
        if done.is_empty() {
            return;
        }
        for object in done {
            self.send(cid, Out::new(object, 1)); // xdg_popup.popup_done
        }
        self.popups.retain(|p| !(p.client == cid && gone.contains(&p.parent)));
        if self.pointer_focus.is_some_and(|(c, s)| c == cid && gone.contains(&s)) {
            self.pointer_focus = None;
        }
        self.damage_all();
    }

    /// Popups that hold the pointer are dismissed by a click anywhere outside
    /// their own client's surfaces (`keep`: the client that was clicked).
    fn dismiss_popups(&mut self, keep: Option<u64>) {
        let roots: Vec<(u64, u32)> = self.popups.iter().filter(|p| p.grab && Some(p.client) != keep).map(|p| (p.client, p.parent)).collect();
        for (cid, parent) in roots {
            self.remove_popups_of(cid, parent);
        }
    }

    /// The surface of a tree (a surface and its subsurfaces) under a point:
    /// (surface, its top-left on screen).
    fn tree_hit(&self, cid: u64, sid: u32, at: (i32, i32), point: (i32, i32), depth: u32) -> Option<(u32, i32, i32)> {
        let s = self.surface(cid, sid)?;
        if depth <= MAX_DEPTH {
            for k in s.children.iter().rev() {
                let Some(c) = self.surface(cid, *k) else { continue };
                let child_at = (at.0.saturating_add(c.sub_pos.0), at.1.saturating_add(c.sub_pos.1));
                if let Some(hit) = self.tree_hit(cid, *k, child_at, point, depth.saturating_add(1)) {
                    return Some(hit);
                }
            }
        }
        let (w, h) = (i32::try_from(s.width).unwrap_or(0), i32::try_from(s.height).unwrap_or(0));
        let within = |(x, y, w, h): (i32, i32, i32, i32)| point.0 >= at.0.saturating_add(x) && point.0 < at.0.saturating_add(x).saturating_add(w) && point.1 >= at.1.saturating_add(y) && point.1 < at.1.saturating_add(y).saturating_add(h);
        let inside = within((0, 0, w, h)) && s.input.as_ref().is_none_or(|rects| rects.iter().any(|r| within(*r)));
        inside.then_some((sid, at.0, at.1))
    }

    /// The topmost popup surface under the pointer.
    fn popup_at(&self, point: (i32, i32)) -> Option<(u64, u32, i32, i32)> {
        self.popups.iter().rev().filter(|p| p.mapped).find_map(|p| {
            let at = self.origin(p.client, p.surface, 0)?;
            self.tree_hit(p.client, p.surface, at, point, 0).map(|(sid, x, y)| (p.client, sid, x, y))
        })
    }

    fn draw_tree(&self, canvas: &mut Canvas, cid: u64, sid: u32, at: (i32, i32), clip: Rect, depth: u32) {
        let Some(s) = self.surface(cid, sid) else { return };
        canvas.blit(at.0, at.1, &s.pixels, s.width, s.height, s.opaque, clip);
        if depth > MAX_DEPTH {
            return;
        }
        for k in &s.children {
            if let Some(c) = self.surface(cid, *k) {
                self.draw_tree(canvas, cid, *k, (at.0.saturating_add(c.sub_pos.0), at.1.saturating_add(c.sub_pos.1)), clip, depth.saturating_add(1));
            }
        }
    }

    /// Make a window fill the screen (or not): it is asked for the new size
    /// and moves there at once.
    pub fn set_mode(&mut self, cid: u64, sid: u32, mode: Mode) {
        let Some(i) = self.windows.iter().position(|w| w.client == cid && w.surface == sid) else { return };
        let size = self.windows.get(i).map(|w| self.size_of(w)).unwrap_or((0, 0));
        let (sw, sh) = (i32::try_from(self.screen_w).unwrap_or(i32::MAX), i32::try_from(self.screen_h).unwrap_or(i32::MAX));
        let (own_frame, geometry) = self.windows.get(i).map(|w| (!w.ssd && self.surface(cid, sid).is_some_and(|s| s.geometry.is_some()), self.geometry_of(w))).unwrap_or((false, (0, 0, 0, 0)));
        let Some(w) = self.windows.get_mut(i) else { return };
        if w.mode == mode {
            return;
        }
        if w.mode == Mode::Normal {
            // The size asked for later is the window's own, without its shadow.
            w.restore = if own_frame { (w.x, w.y, geometry.2, geometry.3) } else { (w.x, w.y, size.0, size.1) };
        }
        w.mode = mode;
        let (x, y, nw, nh) = match mode {
            Mode::Normal => w.restore,
            _ => Self::area(mode, sw, sh, if own_frame { 0 } else { TITLE_H }),
        };
        (w.x, w.y) = (x, y);
        w.filled = (nw, nh);
        self.place_filled(cid, sid);
        self.dragging = None;
        self.resizing = None;
        self.configure(cid, sid, nw, nh, false);
        self.damage_all();
    }

    /// The content area of a window that fills the screen or half of it.
    /// `top`: the height of the frame's title bar above it (0 for none).
    fn area(mode: Mode, sw: i32, sh: i32, top: i32) -> (i32, i32, i32, i32) {
        let (half, h) = (sw / 2, sh.saturating_sub(top));
        match mode {
            Mode::Left => (0, top, half, h),
            Mode::Right => (half, top, sw.saturating_sub(half), h),
            Mode::Fullscreen => (0, 0, sw, sh),
            _ => (0, top, sw, h),
        }
    }

    /// The focused window fills the screen, or goes back (a key or a double click).
    fn toggle_mode(&mut self, mode: Mode) {
        let Some((cid, sid)) = self.keyboard_focus else { return };
        let now = self.windows.iter().find(|w| w.client == cid && w.surface == sid).map(|w| w.mode);
        if let Some(now) = now {
            self.set_mode(cid, sid, if now == mode { Mode::Normal } else { mode });
        }
    }

    /// Send frame callbacks for everything drawn (call after presenting).
    pub fn frames_done(&mut self) {
        let time = self.time();
        let ids: Vec<u64> = self.clients.keys().copied().collect();
        for cid in ids {
            let mut done = Vec::new();
            if let Some(c) = self.clients.get_mut(&cid) {
                for s in c.surfaces.values_mut() {
                    done.append(&mut s.frames);
                }
            }
            for cb in done {
                self.send(cid, Out::new(cb, 0).uint(time));
                self.destroy(cid, cb);
            }
        }
    }

    pub fn has_pending_frames(&self) -> bool {
        self.clients.values().any(|c| c.surfaces.values().any(|s| !s.frames.is_empty()))
    }

    // ------------------------------------------------------------------ clipboard

    /// A new selection: the old client source (if any) is cancelled, every
    /// client hears about the new one, and the host is told.
    fn set_selection(&mut self, new: Selection) {
        if self.selection == new {
            return;
        }
        if let Selection::Client { cid, source } = self.selection.clone() {
            self.send(cid, Out::new(source, 2)); // wl_data_source.cancelled
        }
        let was_ours = matches!(self.selection, Selection::Client { .. });
        self.selection = new;
        self.generation = self.generation.wrapping_add(1);
        // Pastes still waiting for the host's old text get nothing (their pipes close).
        if self.selection != Selection::Host {
            self.host_waiting.clear();
        }
        let ids: Vec<u64> = self.clients.keys().copied().collect();
        for id in ids {
            self.offer_selection(id, None);
        }
        let _ = was_ours;
        let text = self.selection_types().iter().any(|t| TEXT_TYPES.contains(&t.as_str()));
        match self.selection.clone() {
            Selection::Client { cid, source } if text && self.gesture_by(cid) => {
                self.offered_to_host = Some((cid, source));
                self.to_host.push(ToHost::Grab);
            }
            Selection::Host => self.offered_to_host = None,
            _ => {
                // Not the person's own copy: the host keeps nothing of ours.
                if self.offered_to_host.take().is_some() {
                    self.to_host.push(ToHost::Release);
                }
            }
        }
    }

    fn selection_types(&self) -> Vec<String> {
        match &self.selection {
            Selection::None => Vec::new(),
            Selection::Host => TEXT_TYPES.iter().map(|t| (*t).to_string()).collect(),
            Selection::Client { cid, source } => self.clients.get(cid).and_then(|c| c.sources.get(source)).cloned().unwrap_or_default(),
        }
    }

    /// Tell a client's data devices (or just `only`) what the selection is now.
    fn offer_selection(&mut self, cid: u64, only: Option<u32>) {
        let types = self.selection_types();
        let generation = self.generation;
        let focused = self.keyboard_focus.is_some_and(|(c, _)| c == cid);
        let mut devices: Vec<u32> = match only {
            Some(d) => vec![d],
            None => self.clients.get(&cid).map(|c| c.data_devices.clone()).unwrap_or_default(),
        };
        // Version 1 devices always hear; newer ones only with the keyboard.
        devices.retain(|d| focused || self.clients.get(&cid).and_then(|c| c.versions.get(d)).copied().unwrap_or(1) < 2);
        for dev in devices {
            if types.is_empty() {
                self.send(cid, Out::new(dev, 5).object(0)); // selection: none
                continue;
            }
            let Some(c) = self.clients.get_mut(&cid) else { return };
            let id = c.next_server_id;
            c.next_server_id = c.next_server_id.wrapping_add(1).max(SERVER_IDS);
            if c.objects.len() >= MAX_OBJECTS || c.objects.contains_key(&id) {
                c.alive = false; // a client that never destroys its offers
                return;
            }
            c.objects.insert(id, Obj::DataOffer { generation });
            self.send(cid, Out::new(dev, 0).uint(id)); // data_offer
            for t in &types {
                self.send(cid, Out::new(id, 0).string(t)); // wl_data_offer.offer
            }
            self.send(cid, Out::new(dev, 5).object(id)); // selection
        }
    }

    /// A paste: hand the pipe to whoever holds the selection.
    fn receive(&mut self, receiver: u64, mime: &str, fd: std::os::fd::OwnedFd) {
        match self.selection.clone() {
            Selection::Client { cid, source } => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    if c.conn.send_with_fd(Out::new(source, 1).string(mime), fd).is_err() {
                        c.alive = false;
                    }
                }
            }
            Selection::Host => {
                // Only a paste the person just asked for, in the focused window.
                if !self.gesture_by(receiver) {
                    return;
                }
                if self.host_waiting.len() < 16 {
                    if self.host_waiting.is_empty() {
                        self.to_host.push(ToHost::Request);
                    }
                    self.host_waiting.push(fd);
                }
            }
            Selection::None => {}
        }
    }

    /// Whether client `cid` has the keyboard and the person pressed a key or
    /// button in the last 2 seconds: the person is doing this, not a program
    /// on its own.
    fn gesture_by(&self, cid: u64) -> bool {
        self.keyboard_focus.is_some_and(|(c, _)| c == cid) && self.last_input.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
    }

    /// The host copied text: it's the selection now (fetched when pasted).
    pub fn host_grabbed(&mut self) {
        self.set_selection(Selection::Host);
    }

    /// The host's clipboard is empty (or its viewer went away).
    pub fn host_released(&mut self) {
        if self.selection == Selection::Host {
            self.set_selection(Selection::None);
        }
    }

    /// The host's text arrived: write it to every waiting paste, each in a
    /// thread of its own so a slow reader never stalls the compositor.
    pub fn host_text(&mut self, text: &[u8]) {
        for fd in self.host_waiting.drain(..) {
            let data = text.to_vec();
            std::thread::spawn(move || {
                use std::io::Write;
                let _ = File::from(fd).write_all(&data);
            });
        }
    }

    /// The host wants the guest's selection: ask its source for text, read
    /// in a thread (at most 1 MB, 5 s), and get it from the returned channel.
    pub fn fetch_for_host(&mut self) -> Option<std::sync::mpsc::Receiver<Vec<u8>>> {
        let Selection::Client { cid, source } = self.selection.clone() else { return None };
        // Only what was offered (the person's own copy), never a later selection.
        if self.offered_to_host != Some((cid, source)) {
            return None;
        }
        let types = self.selection_types();
        let mime = TEXT_TYPES.iter().find(|t| types.iter().any(|s| s == *t))?.to_string();
        let (reader, writer) = std::io::pipe().ok()?;
        let c = self.clients.get_mut(&cid)?;
        if c.conn.send_with_fd(Out::new(source, 1).string(&mime), writer.into()).is_err() {
            c.alive = false;
            return None;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read;
            use std::os::fd::AsFd;
            let mut reader = reader;
            let mut out = Vec::new();
            let mut buf = [0u8; 16384];
            let start = Instant::now();
            loop {
                let mut fds = [asta_sys::PollFd::new(reader.as_fd(), asta_sys::POLLIN)];
                let left = 5000u128.saturating_sub(start.elapsed().as_millis());
                if left == 0 || !matches!(asta_sys::poll(&mut fds, i32::try_from(left).unwrap_or(5000)), Ok(n) if n > 0) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        out.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                        if out.len() > 1024 * 1024 {
                            out.truncate(1024 * 1024);
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(out);
        });
        Some(rx)
    }

    // ------------------------------------------------------------------ drawing

    pub fn draw(&self, canvas: &mut Canvas, clip: Rect) {
        canvas.clear(clip);
        let focused = self.keyboard_focus;
        for w in self.windows.iter().filter(|w| w.mapped) {
            let Some(s) = self.clients.get(&w.client).and_then(|c| c.surfaces.get(&w.surface)) else { continue };
            let (sw, sh) = (i32::try_from(s.width).unwrap_or(0), i32::try_from(s.height).unwrap_or(0));
            if !self.frameless(w) {
                self.policy.draw_frame(canvas, w.x, w.y, sw, sh, focused == Some((w.client, w.surface)), &w.title, clip);
            }
            self.draw_tree(canvas, w.client, w.surface, (w.x, w.y), clip, 0);
        }
        for p in self.popups.iter().filter(|p| p.mapped) {
            if let Some(at) = self.origin(p.client, p.surface, 0) {
                self.draw_tree(canvas, p.client, p.surface, at, clip, 0);
            }
        }
        if let Some(mode) = self.snap {
            let (x, y, w, h) = Self::area(mode, i32::try_from(self.screen_w).unwrap_or(0), i32::try_from(self.screen_h).unwrap_or(0), TITLE_H);
            let (top, line) = (y.saturating_sub(TITLE_H), 3);
            let full = h.saturating_add(TITLE_H);
            for r in [Rect::new(x, top, w, line), Rect::new(x, top.saturating_add(full).saturating_sub(line), w, line), Rect::new(x, top, line, full), Rect::new(x.saturating_add(w).saturating_sub(line), top, line, full)] {
                canvas.fill(r, 0xff7f_b2e5, clip);
            }
        }
        let (px, py) = self.pointer_pos();
        canvas.cursor(px, py, clip);
    }

    fn pointer_pos(&self) -> (i32, i32) {
        let clamp = |v: f64| if v.is_finite() { v.clamp(-1.0e6, 1.0e6).floor() } else { 0.0 };
        #[allow(clippy::cast_possible_truncation, reason = "clamped to a small range just above")]
        let p = (clamp(self.pointer.0) as i32, clamp(self.pointer.1) as i32);
        p
    }

    // ------------------------------------------------------------------ input

    fn focus_top(&mut self) {
        let top = self.windows.iter().rev().find(|w| w.mapped).map(|w| (w.client, w.surface));
        self.set_keyboard_focus(top);
    }

    fn set_keyboard_focus(&mut self, to: Option<(u64, u32)>) {
        if self.keyboard_focus == to {
            return;
        }
        if let Some((cid, sid)) = self.keyboard_focus {
            let serial = self.serial();
            let kbs = self.clients.get(&cid).map(|c| c.keyboards.clone()).unwrap_or_default();
            for k in kbs {
                self.send(cid, Out::new(k, 2).uint(serial).object(sid));
            }
        }
        self.keyboard_focus = to;
        if let Some((cid, sid)) = to {
            let serial = self.serial();
            let kbs = self.clients.get(&cid).map(|c| c.keyboards.clone()).unwrap_or_default();
            for k in kbs {
                self.send(cid, Out::new(k, 1).uint(serial).object(sid).array(&[]));
                self.send(cid, Out::new(k, 4).uint(serial).uint(self.modifiers).uint(0).uint(0).uint(0));
            }
            // The newly focused client learns what the clipboard holds.
            self.offer_selection(cid, None);
        }
        self.damage = Rect { x: 0, y: 0, w: self.screen_w, h: self.screen_h };
    }

    /// What's under the pointer: the topmost window there, and which part of it.
    fn hit(&self) -> Option<(usize, Part)> {
        let (px, py) = self.pointer_pos();
        self.windows.iter().enumerate().rev().filter(|(_, w)| w.mapped).find_map(|(i, w)| {
            let (sw, sh) = self.size_of(w);
            if self.frameless(w) {
                // Only where the window itself takes input (not its shadow).
                return self.tree_hit(w.client, w.surface, (w.x, w.y), (px, py), 0).map(|_| (i, Part::Content));
            }
            let part = self.policy.hit(w.x, w.y, sw, sh, px, py)?;
            // A window that fills the screen has no edges to drag, and a
            // fullscreen one no frame at all.
            match (w.mode, part) {
                (Mode::Fullscreen, Part::Content) | (Mode::Normal, _) => Some((i, part)),
                (Mode::Fullscreen, _) | (_, Part::Edge(_)) => None,
                _ => Some((i, part)),
            }
        })
    }

    /// The pointer leaves whatever client it was in (a grab starts).
    fn pointer_leave(&mut self) {
        if let Some((cid, sid)) = self.pointer_focus.take() {
            let serial = self.serial();
            for p in self.clients.get(&cid).map(|c| c.pointers.clone()).unwrap_or_default() {
                self.send(cid, Out::new(p, 1).uint(serial).object(sid));
                self.pointer_frame(cid, p);
            }
        }
    }

    /// Ask a window's client to take a new size (0 x 0: its own choice).
    fn configure(&mut self, cid: u64, sid: u32, w: i32, h: i32, resizing: bool) {
        let ids = self.clients.get(&cid).and_then(|c| c.surfaces.get(&sid)).and_then(|s| s.toplevel.zip(s.xdg_surface));
        let Some((toplevel, xdg_surface)) = ids else { return };
        let mut states = Vec::new();
        match self.windows.iter().find(|w| w.client == cid && w.surface == sid).map(|w| w.mode) {
            Some(Mode::Maximized) => states.extend_from_slice(&STATE_MAXIMIZED.to_le_bytes()),
            Some(Mode::Fullscreen) => states.extend_from_slice(&STATE_FULLSCREEN.to_le_bytes()),
            Some(side @ (Mode::Left | Mode::Right)) => {
                let edge = if side == Mode::Left { STATE_TILED_LEFT } else { STATE_TILED_RIGHT };
                for state in [edge, STATE_TILED_TOP, STATE_TILED_BOTTOM] {
                    states.extend_from_slice(&state.to_le_bytes());
                }
            }
            _ => {}
        }
        if resizing {
            states.extend_from_slice(&STATE_RESIZING.to_le_bytes());
        }
        if self.keyboard_focus == Some((cid, sid)) {
            states.extend_from_slice(&STATE_ACTIVATED.to_le_bytes());
        }
        let serial = self.serial();
        self.send(cid, Out::new(toplevel, 0).int(w).int(h).array(&states));
        self.send(cid, Out::new(xdg_surface, 0).uint(serial));
    }

    fn start_resize(&mut self, cid: u64, sid: u32, edges: u32) {
        let Some(w) = self.windows.iter().find(|w| w.client == cid && w.surface == sid) else { return };
        let (sw, sh) = self.size_of(w);
        self.resizing = Some(Resize { client: cid, surface: sid, edges, pointer: self.pointer, start: (w.x, w.y, sw, sh), asked: (sw, sh) });
        self.configure(cid, sid, sw, sh, true);
    }

    /// The pointer moved during a resize: ask for the size it makes.
    fn resize_to_pointer(&mut self) {
        let Some(r) = &self.resizing else { return };
        let Some(w) = self.windows.iter().find(|w| w.client == r.client && w.surface == r.surface) else {
            self.resizing = None;
            return;
        };
        #[allow(clippy::cast_possible_truncation, reason = "pointer coordinates are clamped to the screen")]
        let (dx, dy) = ((self.pointer.0 - r.pointer.0).round() as i32, (self.pointer.1 - r.pointer.1).round() as i32);
        let screen = (i32::try_from(self.screen_w).unwrap_or(i32::MAX), i32::try_from(self.screen_h).unwrap_or(i32::MAX));
        let (_, _, nw, nh) = self.policy.resize(r.start, r.edges, dx, dy, w.min, w.max, screen);
        if (nw, nh) == r.asked {
            return;
        }
        let (cid, sid) = (r.client, r.surface);
        if let Some(r) = &mut self.resizing {
            r.asked = (nw, nh);
        }
        self.configure(cid, sid, nw, nh, true);
    }

    pub fn pointer_moved(&mut self, x: f64, y: f64) {
        let old = self.pointer_pos();
        self.pointer = (x.clamp(0.0, f64::from(self.screen_w.saturating_sub(1))), y.clamp(0.0, f64::from(self.screen_h.saturating_sub(1))));
        let new = self.pointer_pos();
        self.damage = self.damage.union(Rect::new(old.0, old.1, 12, 17)).union(Rect::new(new.0, new.1, 12, 17));
        if self.resizing.is_some() {
            self.resize_to_pointer();
            return;
        }
        if let Some((cid, sid, ox, oy)) = self.dragging {
            let Some(i) = self.windows.iter().position(|w| w.client == cid && w.surface == sid) else {
                self.dragging = None;
                return;
            };
            if self.windows.get(i).is_some_and(|w| w.mode != Mode::Normal) {
                // Snapped or filling the screen: it comes loose once pulled
                // a little, back at its own size under the pointer.
                let pulled = (self.pointer.0 - self.drag_from.0).abs().max((self.pointer.1 - self.drag_from.1).abs());
                if pulled < 12.0 {
                    return;
                }
                self.set_mode(cid, sid, Mode::Normal);
                let width = self.windows.get(i).map(|w| w.restore.2).unwrap_or(0);
                self.dragging = Some((cid, sid, f64::from(width) / 2.0, -f64::from(TITLE_H) / 2.0));
                self.pointer_moved(self.pointer.0, self.pointer.1);
                return;
            }
            // At the top edge it would fill the screen; at a side, that half.
            let snap = self.policy.snap(self.pointer_pos(), (self.screen_w, self.screen_h));
            if snap != self.snap {
                self.snap = snap;
                self.damage_all();
            }
            let bounds = self.windows.get(i).map(|w| self.bounds_of(w));
            // A framed window's title bar stays on the screen; one with its
            // own frame may go up until the window proper touches the top.
            let top = self.windows.get(i).map(|w| if self.frameless(w) { -f64::from(self.geometry_of(w).1) } else { f64::from(TITLE_H) }).unwrap_or(0.0);
            if let (Some(b), Some(w)) = (bounds, self.windows.get_mut(i)) {
                self.damage = self.damage.union(b);
                #[allow(clippy::cast_possible_truncation, reason = "pointer coordinates are clamped to the screen")]
                {
                    w.x = (self.pointer.0 - ox) as i32;
                    w.y = (self.pointer.1 - oy).max(top) as i32;
                }
                if let Some(nb) = self.windows.get(i).map(|w| self.bounds_of(w)) {
                    self.damage = self.damage.union(nb);
                }
            }
            return;
        }
        let under = self.hit();
        let point = self.pointer_pos();
        // Popups are above every window; inside a window, its subsurfaces
        // are above its own surface.
        let target = self.popup_at(point).or_else(|| {
            let w = under.filter(|(_, part)| *part == Part::Content).and_then(|(i, _)| self.windows.get(i))?;
            self.tree_hit(w.client, w.surface, (w.x, w.y), point, 0).map(|(sid, x, y)| (w.client, sid, x, y))
        });
        let focus = target.map(|(c, s, _, _)| (c, s));
        if focus != self.pointer_focus {
            self.pointer_leave();
            self.pointer_focus = focus;
            if let Some((cid, sid, wx, wy)) = target {
                let serial = self.serial();
                for p in self.clients.get(&cid).map(|c| c.pointers.clone()).unwrap_or_default() {
                    self.send(cid, Out::new(p, 0).uint(serial).object(sid).fixed(self.pointer.0 - f64::from(wx)).fixed(self.pointer.1 - f64::from(wy)));
                    self.pointer_frame(cid, p);
                }
            }
        } else if let Some((cid, _, wx, wy)) = target {
            let time = self.time();
            for p in self.clients.get(&cid).map(|c| c.pointers.clone()).unwrap_or_default() {
                self.send(cid, Out::new(p, 2).uint(time).fixed(self.pointer.0 - f64::from(wx)).fixed(self.pointer.1 - f64::from(wy)));
                self.pointer_frame(cid, p);
            }
        }
    }

    pub fn button(&mut self, code: u16, pressed: bool) {
        self.last_input = Some(Instant::now());
        self.buttons = if pressed { self.buttons.saturating_add(1) } else { self.buttons.saturating_sub(1) };
        if !pressed {
            // A grab ends when the button goes up (the client never saw it go down).
            let dragged = self.dragging.take();
            let ended = dragged.is_some();
            if let (Some((cid, sid, ..)), Some(mode)) = (dragged, self.snap.take()) {
                self.set_mode(cid, sid, mode);
            }
            if let Some(r) = self.resizing.take() {
                // The last configure without "resizing"; the size is the client's own.
                let size = self.windows.iter().find(|w| w.client == r.client && w.surface == r.surface).map(|w| self.size_of(w));
                if let Some((w, h)) = size {
                    self.configure(r.client, r.surface, w, h, false);
                }
                self.pointer_moved(self.pointer.0, self.pointer.1);
                return;
            }
            if ended {
                self.pointer_moved(self.pointer.0, self.pointer.1);
                return;
            }
        }
        if pressed && (self.dragging.is_some() || self.resizing.is_some()) {
            return;
        }
        let on_popup = self.popup_at(self.pointer_pos()).map(|(cid, ..)| cid);
        if pressed && on_popup.is_none() {
            let clicked = self.hit().and_then(|(i, _)| self.windows.get(i)).map(|w| w.client);
            self.dismiss_popups(clicked);
        }
        if pressed && on_popup.is_none() {
            match self.hit() {
                Some((i, Part::Close)) => {
                    if let Some(w) = self.windows.get(i) {
                        let (cid, tl) = (w.client, w.toplevel);
                        self.send(cid, Out::new(tl, 1)); // xdg_toplevel.close
                    }
                    return;
                }
                Some((i, part)) => {
                    // Click to focus and raise.
                    let w = self.windows.remove(i);
                    let (cid, sid, wx, wy) = (w.client, w.surface, f64::from(w.x), f64::from(w.y));
                    self.windows.push(w);
                    self.focus_top();
                    match part {
                        Part::TitleBar => {
                            // Twice in a row on one title bar: fill the screen, or go back.
                            let again = self.title_click.take().is_some_and(|(c, s, t)| (c, s) == (cid, sid) && t.elapsed() < std::time::Duration::from_millis(400));
                            if again {
                                self.toggle_mode(Mode::Maximized);
                                return;
                            }
                            self.title_click = Some((cid, sid, Instant::now()));
                            let movable = self.windows.iter().any(|w| w.client == cid && w.surface == sid && w.mode != Mode::Fullscreen);
                            if movable {
                                self.dragging = Some((cid, sid, self.pointer.0 - wx, self.pointer.1 - wy));
                                self.drag_from = self.pointer;
                            }
                            return;
                        }
                        Part::Edge(edges) => {
                            self.start_resize(cid, sid, edges);
                            return;
                        }
                        Part::Content | Part::Close => {}
                    }
                }
                None => {}
            }
        }
        if let Some((cid, _)) = self.pointer_focus {
            let (serial, time) = (self.serial(), self.time());
            for p in self.clients.get(&cid).map(|c| c.pointers.clone()).unwrap_or_default() {
                self.send(cid, Out::new(p, 3).uint(serial).uint(time).uint(u32::from(code)).uint(u32::from(pressed)));
                self.pointer_frame(cid, p);
            }
        }
    }

    pub fn wheel(&mut self, steps: i32) {
        if let Some((cid, _)) = self.pointer_focus {
            let time = self.time();
            for p in self.clients.get(&cid).map(|c| c.pointers.clone()).unwrap_or_default() {
                self.send(cid, Out::new(p, 4).uint(time).uint(0).fixed(-10.0 * f64::from(steps)));
                self.pointer_frame(cid, p);
            }
        }
    }

    pub fn key(&mut self, code: u16, pressed: bool) {
        if pressed {
            self.last_input = Some(Instant::now());
        }
        // Modifier state, in XKB's usual bit order: shift 1, ctrl 4, alt 8.
        let bit = match code {
            42 | 54 => 1,
            29 | 97 => 4,
            56 | 100 => 8,
            _ => 0,
        };
        if bit != 0 {
            self.modifiers = if pressed { self.modifiers | bit } else { self.modifiers & !bit };
        }
        // Ctrl+Alt+M: the focused window fills the screen under its title
        // bar, or goes back. Ctrl+Alt+F: the same without any frame.
        // With the arrows: Left and Right snap it to that half, Up fills
        // the screen, Down puts it back.
        if pressed && self.modifiers & 12 == 12 {
            let mode = match code {
                50 => Some(Mode::Maximized),
                33 => Some(Mode::Fullscreen),
                105 => Some(Mode::Left),
                106 => Some(Mode::Right),
                _ => None,
            };
            if let Some(mode) = mode {
                self.toggle_mode(mode);
                return;
            }
            if let (103 | 108, Some((cid, sid))) = (code, self.keyboard_focus) {
                self.set_mode(cid, sid, if code == 103 { Mode::Maximized } else { Mode::Normal });
                return;
            }
        }
        let Some((cid, _)) = self.keyboard_focus else { return };
        let (serial, time) = (self.serial(), self.time());
        for k in self.clients.get(&cid).map(|c| c.keyboards.clone()).unwrap_or_default() {
            self.send(cid, Out::new(k, 3).uint(serial).uint(time).uint(u32::from(code)).uint(u32::from(pressed)));
            if bit != 0 {
                self.send(cid, Out::new(k, 4).uint(serial).uint(self.modifiers).uint(0).uint(0).uint(0));
            }
        }
    }

    /// Titles and positions of mapped windows (for `asta-compositor --list`-style checks).
    pub fn describe(&self) -> String {
        let mut s = String::new();
        for w in self.windows.iter().filter(|w| w.mapped) {
            let (sw, sh) = self.size_of(w);
            s.push_str(&format!("{}\t{}\t{}\t{}\t{}\n", w.title.replace(['\t', '\n'], " "), w.x, w.y, sw, sh));
        }
        s
    }
}
