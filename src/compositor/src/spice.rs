//! A SPICE guest agent for the GUI: what spice-vdagent does on other
//! distributions, but only the parts Asta needs, inside the compositor.
//!
//! - **Clipboard** with the host (virt-manager, remote-viewer): text copied
//!   on the host can be pasted in Asta's apps and the other way round. Data
//!   only moves when someone pastes ("clipboard by demand"): copying on the
//!   host announces it, and the text crosses only when asked for.
//! - **Mouse**: once an agent is attached, SPICE sends the pointer through it
//!   (absolute positions and buttons) instead of the virtual tablet.
//!
//! The channel is the virtio-serial port `com.redhat.spice.0` (libvirt's
//! `<channel type='spicevmc'>`). Messages are spice-protocol's
//! `VDAgentMessage`s (vd_agent.h), cut into chunks of at most 2048 bytes,
//! each behind a `VDIChunkHeader` naming the port. Everything is
//! little-endian. Text only (UTF-8): no images, no file transfer, no
//! monitor configuration.

use std::fs::File;
use std::io::{Read, Write};

/// The port's name (udev would link /dev/virtio-ports/<name>; Asta has no
/// udev, so it's found in sysfs).
pub const PORT_NAME: &str = "com.redhat.spice.0";

/// The port's device, /dev/vportNpM, if the VM has one.
fn find_port() -> Option<String> {
    for entry in std::fs::read_dir("/sys/class/virtio-ports").ok()?.flatten() {
        let Ok(name) = std::fs::read_to_string(entry.path().join("name")) else { continue };
        if name.trim() == PORT_NAME {
            return Some(format!("/dev/{}", entry.file_name().to_string_lossy()));
        }
    }
    None
}

const VDP_CLIENT_PORT: u32 = 1;
const VDP_SERVER_PORT: u32 = 2;
const PROTOCOL: u32 = 1;
const MAX_CHUNK: usize = 2048;
/// The most clipboard text we take or send.
const MAX_TEXT: usize = 1024 * 1024;

// Message types (VD_AGENT_*).
const MOUSE_STATE: u32 = 1;
const CLIPBOARD: u32 = 4;
const ANNOUNCE_CAPABILITIES: u32 = 6;
const CLIPBOARD_GRAB: u32 = 7;
const CLIPBOARD_REQUEST: u32 = 8;
const CLIPBOARD_RELEASE: u32 = 9;
const CLIENT_DISCONNECTED: u32 = 13;

// Capability bits (VD_AGENT_CAP_*).
const CAP_MOUSE_STATE: u32 = 0;
const CAP_CLIPBOARD_BY_DEMAND: u32 = 5;
const CAP_GUEST_LINEEND_LF: u32 = 8;

/// VD_AGENT_CLIPBOARD_UTF8_TEXT.
const UTF8_TEXT: u32 = 1;

/// VD_AGENT_*BUTTON_MASK (vd_agent.h): the agent's own numbering, one bit up
/// from SPICE_MOUSE_BUTTON_MASK_* in the SPICE protocol (bit 0 is unused).
pub const BUTTON_LEFT: u32 = 1 << 1;
pub const BUTTON_MIDDLE: u32 = 1 << 2;
pub const BUTTON_RIGHT: u32 = 1 << 3;
pub const BUTTON_UP: u32 = 1 << 4;
pub const BUTTON_DOWN: u32 = 1 << 5;

#[derive(Debug, PartialEq, Eq)]
pub enum FromHost {
    /// The host's clipboard has text (not sent yet).
    Grab,
    /// The host's clipboard has nothing for us any more.
    Release,
    /// The host wants the guest's clipboard text.
    Request,
    /// The text we asked for.
    Text(Vec<u8>),
    /// Pointer position (pixels on the guest's screen) and buttons.
    Mouse { x: u32, y: u32, buttons: u32 },
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at.checked_add(4)?).and_then(|s| s.try_into().ok()).map(u32::from_le_bytes)
}

/// One message as bytes on the port: chunk headers and all.
pub fn encode(kind: u32, data: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(data.len().saturating_add(20));
    msg.extend_from_slice(&PROTOCOL.to_le_bytes());
    msg.extend_from_slice(&kind.to_le_bytes());
    msg.extend_from_slice(&0u64.to_le_bytes()); // opaque
    msg.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
    msg.extend_from_slice(data);
    let mut out = Vec::with_capacity(msg.len().saturating_add(msg.len().checked_div(MAX_CHUNK).unwrap_or(0).saturating_add(1).saturating_mul(8)));
    for chunk in msg.chunks(MAX_CHUNK) {
        out.extend_from_slice(&VDP_CLIENT_PORT.to_le_bytes());
        out.extend_from_slice(&u32::try_from(chunk.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

/// Reassembles chunks into messages, one buffer per port (the client's and
/// the server's messages may interleave).
#[derive(Default)]
pub struct Decoder {
    raw: Vec<u8>,
    ports: [Vec<u8>; 2],
}

impl Decoder {
    /// Feed bytes read from the port; returns what they completed.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<(u32, Vec<u8>)>, String> {
        self.raw.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let (Some(port), Some(size)) = (u32_at(&self.raw, 0), u32_at(&self.raw, 4)) {
            let size = usize::try_from(size).map_err(|e| e.to_string())?;
            if size > MAX_CHUNK.saturating_mul(4) {
                return Err(format!("chunk of {} bytes", size));
            }
            let end = size.saturating_add(8);
            if self.raw.len() < end {
                break;
            }
            let chunk: Vec<u8> = self.raw.drain(..end).skip(8).collect();
            let buf = match port {
                VDP_CLIENT_PORT => &mut self.ports[0],
                VDP_SERVER_PORT => &mut self.ports[1],
                _ => continue,
            };
            buf.extend_from_slice(&chunk);
            // Whole messages: a 20-byte header and its data.
            while let Some(len) = u32_at(buf, 16) {
                let total = usize::try_from(len).map_err(|e| e.to_string())?.saturating_add(20);
                if total > MAX_TEXT.saturating_add(64) {
                    return Err(format!("message of {} bytes", total));
                }
                if buf.len() < total {
                    break;
                }
                let msg: Vec<u8> = buf.drain(..total).collect();
                let kind = u32_at(&msg, 4).unwrap_or(0);
                out.push((kind, msg.get(20..).unwrap_or(&[]).to_vec()));
            }
        }
        Ok(out)
    }
}

/// Turn a message into what the compositor acts on (None: nothing to do,
/// or a reply the agent sends itself).
pub fn interpret(kind: u32, data: &[u8]) -> Option<FromHost> {
    match kind {
        MOUSE_STATE => Some(FromHost::Mouse { x: u32_at(data, 0)?, y: u32_at(data, 4)?, buttons: u32_at(data, 8)? }),
        CLIPBOARD_GRAB => {
            let types: Vec<u32> = data.chunks_exact(4).filter_map(|c| c.try_into().ok().map(u32::from_le_bytes)).collect();
            Some(if types.contains(&UTF8_TEXT) { FromHost::Grab } else { FromHost::Release })
        }
        CLIPBOARD_REQUEST => (u32_at(data, 0)? == UTF8_TEXT).then_some(FromHost::Request),
        CLIPBOARD => {
            let text = if u32_at(data, 0)? == UTF8_TEXT { data.get(4..).unwrap_or(&[]) } else { &[] };
            Some(FromHost::Text(text.get(..text.len().min(MAX_TEXT)).unwrap_or(&[]).to_vec()))
        }
        CLIPBOARD_RELEASE | CLIENT_DISCONNECTED => Some(FromHost::Release),
        _ => None,
    }
}

fn capabilities(request: bool) -> Vec<u8> {
    let caps: u32 = (1 << CAP_MOUSE_STATE) | (1 << CAP_CLIPBOARD_BY_DEMAND) | (1 << CAP_GUEST_LINEEND_LF);
    let mut d = Vec::new();
    d.extend_from_slice(&u32::from(request).to_le_bytes());
    d.extend_from_slice(&caps.to_le_bytes());
    d
}

/// The agent: the open port and what's been read from it.
pub struct Agent {
    pub port: File,
    decoder: Decoder,
}

impl Agent {
    /// Open the port if the VM has one, and introduce ourselves.
    pub fn open() -> Option<Agent> {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NONBLOCK: i32 = 0o4000;
        let path = find_port()?;
        let port = std::fs::OpenOptions::new().read(true).write(true).custom_flags(O_NONBLOCK).open(&path).ok()?;
        let mut a = Agent { port, decoder: Decoder::default() };
        a.send(ANNOUNCE_CAPABILITIES, &capabilities(true));
        eprintln!("asta-compositor: SPICE agent on {} ({}): clipboard with the host", path, PORT_NAME);
        Some(a)
    }

    fn send(&mut self, kind: u32, data: &[u8]) {
        // Small messages; if the host isn't reading, they're dropped.
        let _ = self.port.write_all(&encode(kind, data));
    }

    /// Everything the host sent since last time. Answers capability
    /// requests itself. Err when the port is broken (stop using it).
    pub fn read(&mut self) -> Result<Vec<FromHost>, String> {
        let mut buf = [0u8; 16384];
        let mut out = Vec::new();
        loop {
            match self.port.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for (kind, data) in self.decoder.feed(buf.get(..n).unwrap_or(&[]))? {
                        if kind == ANNOUNCE_CAPABILITIES && u32_at(&data, 0).unwrap_or(0) != 0 {
                            self.send(ANNOUNCE_CAPABILITIES, &capabilities(false));
                        }
                        out.extend(interpret(kind, &data));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(out)
    }

    pub fn grab(&mut self) {
        self.send(CLIPBOARD_GRAB, &UTF8_TEXT.to_le_bytes());
    }

    pub fn release(&mut self) {
        self.send(CLIPBOARD_RELEASE, &[]);
    }

    pub fn request(&mut self) {
        self.send(CLIPBOARD_REQUEST, &UTF8_TEXT.to_le_bytes());
    }

    pub fn text(&mut self, text: &[u8]) {
        let mut d = UTF8_TEXT.to_le_bytes().to_vec();
        d.extend_from_slice(text.get(..text.len().min(MAX_TEXT)).unwrap_or(&[]));
        self.send(CLIPBOARD, &d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_through_chunks() -> Result<(), String> {
        // A long text crosses several 2048-byte chunks.
        let text: Vec<u8> = (0..5000u32).map(|i| b'a'.saturating_add(u8::try_from(i % 26).unwrap_or(0))).collect();
        let mut data = UTF8_TEXT.to_le_bytes().to_vec();
        data.extend_from_slice(&text);
        let bytes = encode(CLIPBOARD, &data);
        assert_eq!(u32_at(&bytes, 0), Some(VDP_CLIENT_PORT));
        assert_eq!(u32_at(&bytes, 4), Some(2048));
        let mut d = Decoder::default();
        // Fed in awkward pieces.
        let mut got = Vec::new();
        for piece in bytes.chunks(777) {
            got.extend(d.feed(piece)?);
        }
        assert_eq!(got.len(), 1);
        let (kind, payload) = got.remove(0);
        assert_eq!(interpret(kind, &payload), Some(FromHost::Text(text)));
        Ok(())
    }

    #[test]
    fn host_messages_are_understood() -> Result<(), String> {
        let grab = encode(CLIPBOARD_GRAB, &[1, 0, 0, 0, 2, 0, 0, 0]);
        let image_only = encode(CLIPBOARD_GRAB, &[2, 0, 0, 0]);
        let req = encode(CLIPBOARD_REQUEST, &[1, 0, 0, 0]);
        let mut mouse = Vec::new();
        for v in [640u32, 400, BUTTON_LEFT] {
            mouse.extend_from_slice(&v.to_le_bytes());
        }
        mouse.push(0);
        let mouse = encode(MOUSE_STATE, &mouse);
        let mut d = Decoder::default();
        let all: Vec<u8> = [grab, image_only, req, mouse, encode(CLIPBOARD_RELEASE, &[]), encode(99, &[1, 2, 3])].concat();
        let got: Vec<FromHost> = d.feed(&all)?.into_iter().filter_map(|(k, p)| interpret(k, &p)).collect();
        assert_eq!(got, vec![FromHost::Grab, FromHost::Release, FromHost::Request, FromHost::Mouse { x: 640, y: 400, buttons: BUTTON_LEFT }, FromHost::Release]);
        Ok(())
    }

    #[test]
    fn button_bits_are_the_agents() {
        // vd_agent.h: VD_AGENT_LBUTTON_MASK (1 << 1) ... VD_AGENT_DBUTTON_MASK (1 << 5).
        assert_eq!((BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_UP, BUTTON_DOWN), (2, 4, 8, 16, 32));
    }

    #[test]
    fn nonsense_is_an_error_not_a_panic() {
        let mut d = Decoder::default();
        let mut huge = VDP_CLIENT_PORT.to_le_bytes().to_vec();
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(d.feed(&huge).is_err());
        let mut d = Decoder::default();
        assert!(d.feed(&[1, 0]).is_ok_and(|m| m.is_empty()));
        assert_eq!(interpret(MOUSE_STATE, &[1, 2]), None);
    }
}
