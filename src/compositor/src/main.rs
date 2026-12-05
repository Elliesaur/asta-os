//! asta-compositor: Asta's Wayland compositor.
//!
//! Drives the first connected display through KMS, renders in software, and
//! serves Wayland on /run/wayland/wayland-0. Windows get a title bar (drag to
//! move, x to close); clicking a window focuses and raises it.
//!
//! The socket is open to every local user, so apps run by Claude as the
//! claude user can show windows; anyone who can connect can see and type into
//! windows, which is the usual Wayland trade-off on a single-user machine.

#![forbid(unsafe_code)]

mod display;
mod input;
mod render;
mod server;
mod spice;
mod vt;
mod wm;

use asta_sys::{PollFd, POLLERR, POLLHUP, POLLIN};
use display::{Display, Rect};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::time::{Duration, Instant};

const SOCKET_DIR: &str = "/run/wayland";
const SOCKET: &str = "/run/wayland/wayland-0";
/// What's on screen, for tests and tools: in a root-only directory (never
/// the shared socket directory), replaced atomically, never through a symlink.
const STATE_DIR: &str = "/run/asta";
const STATE: &str = "/run/asta/windows";

fn main() {
    if let Err(e) = run() {
        eprintln!("asta-compositor: {}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    // Our own terminal first (graphics mode, keyboard off), then the display.
    let vt = vt::Vt::take();
    let mut display = Display::open_first()?;
    eprintln!("asta-compositor: {}x{} at {} Hz", display.width, display.height, display.refresh);
    std::fs::create_dir_all(STATE_DIR).map_err(|e| format!("{}: {}", STATE_DIR, e))?;
    std::fs::create_dir_all(SOCKET_DIR).map_err(|e| format!("{}: {}", SOCKET_DIR, e))?;
    std::fs::set_permissions(SOCKET_DIR, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(|e| format!("{}: {}", SOCKET, e))?;
    std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o666)).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let mut canvas = render::Canvas::new(display.width, display.height);
    let mut server = server::Server::new(display.width, display.height, display.refresh);
    let mut devices = input::open_all();
    // The SPICE agent, when the VM has its channel (virt-manager does).
    let mut agent = spice::Agent::open();
    let mut agent_buttons: u32 = 0;
    // Guest text on its way to the host.
    let mut for_host: Vec<std::sync::mpsc::Receiver<Vec<u8>>> = Vec::new();
    let mut last_devices = Instant::now();
    let mut last_state = String::new();
    // Whether our terminal is shown (we own the display), and the modifiers
    // held, for Ctrl+Alt+Fn.
    let mut active = true;
    let (mut ctrl, mut alt) = ([false; 2], [false; 2]);

    loop {
        // Switched to (back from a text terminal) or away (by someone else).
        if let Some(vt) = &vt {
            let shown = vt.shown();
            if shown && !active {
                vt.claim();
                match display.reclaim() {
                    Ok(()) => {
                        active = true;
                        server.damage = Rect::new(0, 0, i32::try_from(display.width).unwrap_or(i32::MAX), i32::try_from(display.height).unwrap_or(i32::MAX));
                    }
                    Err(e) => eprintln!("asta-compositor: {}", e),
                }
            } else if !shown && active {
                display.release();
                active = false;
            }
        }
        // Draw what changed, then let clients draw their next frame.
        if active && !server.damage.empty() {
            let damage = server.damage;
            server.damage = Rect::default();
            server.draw(&mut canvas, damage);
            display.present(&canvas.px, damage)?;
        }
        // The list of windows first: a client that hears its frame is done
        // (and says "shown") can then find itself in the list.
        let state = server.describe();
        if state != last_state {
            let tmp = format!("{}.new", STATE);
            let _ = std::fs::remove_file(&tmp);
            let written = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).and_then(|mut f| std::io::Write::write_all(&mut f, state.as_bytes()));
            match written.and_then(|()| std::fs::rename(&tmp, STATE)) {
                Ok(()) => last_state = state,
                Err(e) => eprintln!("asta-compositor: {}: {}", STATE, e),
            }
        }
        server.frames_done();
        // Clipboard news for the host.
        if let Some(a) = agent.as_mut() {
            for msg in server.to_host.drain(..) {
                match msg {
                    server::ToHost::Grab => a.grab(),
                    server::ToHost::Release => a.release(),
                    server::ToHost::Request => a.request(),
                }
            }
            for_host.retain(|rx| match rx.try_recv() {
                Ok(text) => {
                    a.text(&text);
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
            });
        } else {
            server.to_host.clear();
        }
        server.flush_all();

        // Wait for the listener, the clients and the input devices.
        let ids: Vec<u64> = server.clients.keys().copied().collect();
        let mut fds = vec![PollFd::new(listener.as_fd(), POLLIN)];
        for id in &ids {
            if let Some(s) = server.client_stream(*id) {
                let events = if server.client_pending(*id) { POLLIN | asta_sys::POLLOUT } else { POLLIN };
                fds.push(PollFd::new(s.as_fd(), events));
            }
        }
        for d in &devices {
            fds.push(PollFd::new(d.file.as_fd(), POLLIN));
        }
        let agent_at = fds.len();
        if let Some(a) = &agent {
            fds.push(PollFd::new(a.port.as_fd(), POLLIN));
        }
        let timeout = if server.has_pending_frames() || !for_host.is_empty() { 16 } else if active { 1000 } else { 250 };
        match asta_sys::poll(&mut fds, timeout) {
            Ok(_) | Err(asta_sys::EINTR) => {}
            Err(e) => return Err(format!("poll: {}", e)),
        }
        if fds.first().is_some_and(|f| f.revents & POLLIN != 0) {
            while let Ok((stream, _)) = listener.accept() {
                // Non-blocking: a client that stops reading must never stall
                // the compositor (its output queues, up to a limit).
                if server.clients.len() < 64 && stream.set_nonblocking(true).is_ok() {
                    server.add_client(stream);
                }
            }
        }
        for (i, id) in ids.iter().enumerate() {
            let revents = fds.get(i.saturating_add(1)).map(|f| f.revents).unwrap_or(0);
            if revents & (POLLIN | POLLHUP | POLLERR) != 0 {
                server.readable(*id);
            } else if revents & asta_sys::POLLOUT != 0 {
                server.flush(*id);
            }
        }
        let first_dev = ids.len().saturating_add(1);
        for (i, dev) in devices.iter_mut().enumerate() {
            if fds.get(first_dev.saturating_add(i)).is_some_and(|f| f.revents & POLLIN != 0) {
                for ev in dev.read() {
                    // Another terminal is shown: its keys aren't ours.
                    if !active {
                        continue;
                    }
                    if let input::Event::Key { code, pressed } = ev {
                        match code {
                            vt::KEY_LEFTCTRL => ctrl[0] = pressed,
                            vt::KEY_RIGHTCTRL => ctrl[1] = pressed,
                            vt::KEY_LEFTALT => alt[0] = pressed,
                            vt::KEY_RIGHTALT => alt[1] = pressed,
                            _ => {}
                        }
                        let target = vt::function_key(code).filter(|_| pressed && ctrl.contains(&true) && alt.contains(&true));
                        if let (Some(vt), Some(n)) = (&vt, target) {
                            if n != vt.number {
                                // Let go of the modifiers in the apps, give up the display, switch.
                                for (held, code) in [(ctrl[0], vt::KEY_LEFTCTRL), (ctrl[1], vt::KEY_RIGHTCTRL), (alt[0], vt::KEY_LEFTALT), (alt[1], vt::KEY_RIGHTALT)] {
                                    if held {
                                        server.key(code, false);
                                    }
                                }
                                ctrl = [false; 2];
                                alt = [false; 2];
                                display.release();
                                active = false;
                                vt.switch_to(n);
                            }
                            continue;
                        }
                    }
                    match ev {
                        input::Event::Absolute { x, y } => {
                            let (px, py) = server.pointer;
                            let nx = x.map(|f| f * f64::from(server.screen_w)).unwrap_or(px);
                            let ny = y.map(|f| f * f64::from(server.screen_h)).unwrap_or(py);
                            server.pointer_moved(nx, ny);
                        }
                        input::Event::Relative { dx, dy } => {
                            let (px, py) = server.pointer;
                            server.pointer_moved(px + f64::from(dx), py + f64::from(dy));
                        }
                        input::Event::Wheel(n) => server.wheel(n),
                        input::Event::Button { code, pressed } => server.button(code, pressed),
                        input::Event::Key { code, pressed } => server.key(code, pressed),
                    }
                }
            }
        }
        // The host: clipboard and (once the agent is attached) the mouse.
        if fds.get(agent_at).is_some_and(|f| f.revents & (POLLIN | POLLHUP | POLLERR) != 0) {
            let got = agent.as_mut().map(|a| a.read());
            match got {
                Some(Ok(msgs)) => {
                    for m in msgs {
                        match m {
                            spice::FromHost::Grab => server.host_grabbed(),
                            spice::FromHost::Release => server.host_released(),
                            spice::FromHost::Text(text) => server.host_text(&text),
                            spice::FromHost::Request => match server.fetch_for_host() {
                                Some(rx) => for_host.push(rx),
                                // Nothing the person copied: an empty answer, so the host isn't left waiting.
                                None => {
                                    if let Some(a) = agent.as_mut() {
                                        a.text(&[]);
                                    }
                                }
                            },
                            spice::FromHost::Mouse { x, y, buttons } if active => {
                                server.pointer_moved(f64::from(x), f64::from(y));
                                for (mask, code) in [(spice::BUTTON_LEFT, input::BTN_LEFT), (spice::BUTTON_MIDDLE, input::BTN_MIDDLE), (spice::BUTTON_RIGHT, input::BTN_RIGHT)] {
                                    if (buttons ^ agent_buttons) & mask != 0 {
                                        server.button(code, buttons & mask != 0);
                                    }
                                }
                                // The wheel is a button press per step.
                                let pressed = buttons & !agent_buttons;
                                if pressed & spice::BUTTON_UP != 0 {
                                    server.wheel(1);
                                }
                                if pressed & spice::BUTTON_DOWN != 0 {
                                    server.wheel(-1);
                                }
                                agent_buttons = buttons;
                            }
                            spice::FromHost::Mouse { .. } => {}
                        }
                    }
                }
                Some(Err(e)) => {
                    eprintln!("asta-compositor: SPICE agent: {}; stopping it", e);
                    agent = None;
                }
                None => {}
            }
        }
        // Devices can appear later (USB passthrough): look again now and then.
        if last_devices.elapsed() > Duration::from_secs(5) && devices.is_empty() {
            devices = input::open_all();
            last_devices = Instant::now();
        }
    }
}
