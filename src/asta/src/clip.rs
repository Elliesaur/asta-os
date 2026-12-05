//! `asta clip copy` and `asta clip paste`: the GUI's clipboard from the
//! command line (what wl-copy and wl-paste are elsewhere), for scripts and
//! coding agents. It's the same clipboard the host shares through SPICE.
//!
//! A Wayland client with no window: Asta's compositor tells every client
//! about the selection, not only the focused one.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use wayland_wire::{Connection, Out};

const REGISTRY: u32 = 2;
const SYNC: u32 = 3;
const SEAT: u32 = 4;
const MANAGER: u32 = 5;
const DEVICE: u32 = 6;
const SYNC2: u32 = 7;
const SOURCE: u32 = 8;
const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "TEXT", "STRING"];
const MAX: usize = 1024 * 1024;

fn wire(e: wayland_wire::WireError) -> String {
    e.to_string()
}

/// Connected, with a data device, and the current selection (its offer and types).
struct Clip {
    conn: Connection,
    selection: Option<(u32, Vec<String>)>,
}

fn connect() -> Result<Clip, String> {
    let path = std::env::var("WAYLAND_DISPLAY").map(|d| if d.starts_with('/') { d } else { format!("/run/wayland/{}", d) }).unwrap_or_else(|_unset| "/run/wayland/wayland-0".into());
    let stream = UnixStream::connect(&path).map_err(|e| format!("{}: {} (is the GUI running? asta gui start)", path, e))?;
    let mut conn = Connection::new(stream);
    conn.send(Out::new(1, 1).uint(REGISTRY)).map_err(wire)?;
    conn.send(Out::new(1, 0).uint(SYNC)).map_err(wire)?;
    conn.flush().map_err(wire)?;
    let mut globals: HashMap<String, u32> = HashMap::new();
    'registry: loop {
        if !conn.fill().map_err(wire)? {
            return Err("the compositor closed the connection".into());
        }
        while let Some(mut m) = conn.next_message().map_err(wire)? {
            match (m.object, m.opcode) {
                (REGISTRY, 0) => {
                    let (name, iface) = (m.uint().map_err(wire)?, m.string().map_err(wire)?.unwrap_or_default());
                    globals.insert(iface, name);
                }
                (SYNC, 0) => break 'registry,
                _ => {}
            }
        }
    }
    let (Some(seat), Some(manager)) = (globals.get("wl_seat"), globals.get("wl_data_device_manager")) else {
        return Err("the compositor has no clipboard".into());
    };
    conn.send(Out::new(REGISTRY, 0).uint(*seat).string("wl_seat").uint(1).uint(SEAT)).map_err(wire)?;
    conn.send(Out::new(REGISTRY, 0).uint(*manager).string("wl_data_device_manager").uint(1).uint(MANAGER)).map_err(wire)?;
    conn.send(Out::new(MANAGER, 1).uint(DEVICE).object(SEAT)).map_err(wire)?;
    conn.send(Out::new(1, 0).uint(SYNC2)).map_err(wire)?;
    conn.flush().map_err(wire)?;
    // The compositor announces the selection as soon as the device exists.
    let mut offers: HashMap<u32, Vec<String>> = HashMap::new();
    let mut selection = None;
    'device: loop {
        if !conn.fill().map_err(wire)? {
            return Err("the compositor closed the connection".into());
        }
        while let Some(mut m) = conn.next_message().map_err(wire)? {
            match (m.object, m.opcode) {
                (DEVICE, 0) => {
                    offers.insert(m.uint().map_err(wire)?, Vec::new());
                }
                (DEVICE, 5) => {
                    let id = m.uint().map_err(wire)?;
                    selection = offers.remove(&id).map(|t| (id, t));
                }
                (id, 0) if offers.contains_key(&id) => {
                    let mime = m.string().map_err(wire)?.unwrap_or_default();
                    if let Some(t) = offers.get_mut(&id) {
                        t.push(mime);
                    }
                }
                (SYNC2, 0) => break 'device,
                _ => {}
            }
        }
    }
    Ok(Clip { conn, selection })
}

/// Print the clipboard's text.
pub fn paste() -> Result<u8, String> {
    let mut clip = connect()?;
    let Some((offer, types)) = clip.selection.take() else { return Err("the clipboard is empty".into()) };
    let Some(mime) = TEXT_TYPES.iter().find(|t| types.iter().any(|s| s == *t)) else { return Err("the clipboard has no text".into()) };
    let (mut reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    clip.conn.send_with_fd(Out::new(offer, 1).string(mime), writer.into()).map_err(wire)?;
    clip.conn.flush().map_err(wire)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    let start = std::time::Instant::now();
    loop {
        let left = 5000u128.saturating_sub(start.elapsed().as_millis());
        let mut fds = [asta_sys::PollFd::new(reader.as_fd(), asta_sys::POLLIN)];
        if left == 0 || !matches!(asta_sys::poll(&mut fds, i32::try_from(left).unwrap_or(5000)), Ok(n) if n > 0) {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                out.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                if out.len() >= MAX {
                    out.truncate(MAX);
                    break;
                }
            }
        }
    }
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())?;
    Ok(0)
}

/// Copy standard input: a background `asta clip serve` holds it until
/// something else is copied, so this returns at once (like wl-copy).
pub fn copy() -> Result<u8, String> {
    let mut text = Vec::new();
    std::io::stdin().take(u64::try_from(MAX).unwrap_or(u64::MAX)).read_to_end(&mut text).map_err(|e| e.to_string())?;
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(me).args(["clip", "serve"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&text).map_err(|e| e.to_string())?;
    }
    // It says "ok" once the selection is set (or exits with an error).
    let mut answer = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = std::io::BufRead::read_line(&mut std::io::BufReader::new(out.take(16)), &mut answer);
    }
    if answer.trim() == "ok" {
        return Ok(0);
    }
    // It has already said why (its stderr is ours).
    match child.wait() {
        Ok(st) if st.success() => Err("couldn't set the clipboard".into()),
        _ => Ok(1),
    }
}

/// The background half of `copy`: set the selection, then hand the text to
/// every paste until the compositor says something else was copied.
pub fn serve() -> Result<u8, String> {
    // Its own session: it outlives the shell that ran `asta clip copy`.
    let _ = asta_sys::setsid();
    let mut text = Vec::new();
    std::io::stdin().take(u64::try_from(MAX).unwrap_or(u64::MAX)).read_to_end(&mut text).map_err(|e| e.to_string())?;
    let mut clip = connect()?;
    clip.conn.send(Out::new(MANAGER, 0).uint(SOURCE)).map_err(wire)?;
    for t in TEXT_TYPES {
        clip.conn.send(Out::new(SOURCE, 0).string(t)).map_err(wire)?;
    }
    clip.conn.send(Out::new(DEVICE, 1).object(SOURCE).uint(0)).map_err(wire)?;
    clip.conn.flush().map_err(wire)?;
    {
        // Tell `copy` it's done (it reads this one line, then exits).
        let mut out = std::io::stdout();
        let _ = out.write_all(b"ok\n");
        let _ = out.flush();
    }
    loop {
        if !clip.conn.fill().map_err(wire)? {
            return Ok(0);
        }
        while let Some(mut m) = clip.conn.next_message().map_err(wire)? {
            match (m.object, m.opcode) {
                (SOURCE, 1) => {
                    let _mime = m.string().map_err(wire)?;
                    let fd = clip.conn.take_fd().map_err(wire)?;
                    let data = text.clone();
                    std::thread::spawn(move || {
                        let _ = std::fs::File::from(fd).write_all(&data);
                    });
                }
                (SOURCE, 2) => return Ok(0), // cancelled: something else was copied
                _ => {}
            }
        }
        clip.conn.flush().map_err(wire)?;
    }
}
