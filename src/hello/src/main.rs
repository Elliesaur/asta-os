//! asta-hello: opens a 400x300 window titled "Hello from Asta" with a known
//! picture (orange left half, green right half, a white square in the
//! middle), prints "shown" once the compositor has drawn it, and exits when
//! the window is closed.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::net::UnixStream;
use wayland_wire::{Connection, Out};

const W: u32 = 400;
const H: u32 = 300;

fn main() {
    if let Err(e) = run() {
        eprintln!("asta-hello: {}", e);
        std::process::exit(1);
    }
}

fn picture() -> Vec<u8> {
    let mut px = Vec::with_capacity(usize::try_from(W.saturating_mul(H).saturating_mul(4)).unwrap_or(0));
    for y in 0..H {
        for x in 0..W {
            let in_square = (150..250).contains(&x) && (100..200).contains(&y);
            let c: u32 = if in_square {
                0xffff_ffff
            } else if x < W / 2 {
                0xffe6_7e22
            } else {
                0xff27_ae60
            };
            px.extend_from_slice(&c.to_le_bytes());
        }
    }
    px
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var("WAYLAND_DISPLAY").map(|d| if d.starts_with('/') { d } else { format!("/run/wayland/{}", d) }).unwrap_or_else(|_unset| "/run/wayland/wayland-0".into());
    let mut c = Connection::new(UnixStream::connect(&path).map_err(|e| format!("{}: {}", path, e))?);

    // Find the globals.
    c.send(Out::new(1, 1).uint(2))?; // get_registry -> 2
    c.send(Out::new(1, 0).uint(3))?; // sync -> 3
    c.flush()?;
    let mut globals: HashMap<String, (u32, u32)> = HashMap::new();
    'registry: loop {
        c.fill()?;
        while let Some(mut m) = c.next_message()? {
            match (m.object, m.opcode) {
                (2, 0) => {
                    let (name, iface, version) = (m.uint()?, m.string()?.unwrap_or_default(), m.uint()?);
                    globals.insert(iface, (name, version));
                }
                (3, 0) => break 'registry,
                _ => {}
            }
        }
    }
    let need = |n: &str| globals.get(n).copied().ok_or(format!("the compositor has no {}", n));
    let (comp, shm, wm) = (need("wl_compositor")?, need("wl_shm")?, need("xdg_wm_base")?);
    c.send(Out::new(2, 0).uint(comp.0).string("wl_compositor").uint(4).uint(4))?;
    c.send(Out::new(2, 0).uint(shm.0).string("wl_shm").uint(1).uint(5))?;
    c.send(Out::new(2, 0).uint(wm.0).string("xdg_wm_base").uint(1).uint(6))?;
    c.send(Out::new(4, 0).uint(7))?; // surface 7
    c.send(Out::new(6, 2).uint(8).object(7))?; // xdg_surface 8
    c.send(Out::new(8, 1).uint(9))?; // toplevel 9
    c.send(Out::new(9, 2).string("Hello from Asta"))?;
    c.send(Out::new(9, 3).string("asta-hello"))?;
    c.send(Out::new(7, 6))?; // commit, to get a configure
    c.flush()?;

    let mut shown = false;
    loop {
        c.fill()?;
        while let Some(mut m) = c.next_message()? {
            match (m.object, m.opcode) {
                (8, 0) => {
                    let serial = m.uint()?;
                    c.send(Out::new(8, 4).uint(serial))?; // ack_configure
                    if !shown {
                        let pixels = picture();
                        let fd = asta_sys::drm::memfd("asta-hello")?;
                        let mut f = std::fs::File::from(fd);
                        f.write_all(&pixels)?;
                        let size = i32::try_from(pixels.len())?;
                        c.send_with_fd(Out::new(5, 0).uint(10).int(size), f.into())?; // pool 10
                        c.send(Out::new(10, 0).uint(11).int(0).int(i32::try_from(W)?).int(i32::try_from(H)?).int(i32::try_from(W * 4)?).uint(1))?;
                        c.send(Out::new(7, 1).object(11).int(0).int(0))?; // attach
                        c.send(Out::new(7, 9).int(0).int(0).int(i32::try_from(W)?).int(i32::try_from(H)?))?;
                        c.send(Out::new(7, 3).uint(12))?; // frame callback 12
                        c.send(Out::new(7, 6))?;
                    }
                }
                (12, 0) if !shown => {
                    shown = true;
                    println!("shown");
                    std::io::stdout().flush()?;
                }
                (6, 0) => {
                    let serial = m.uint()?;
                    c.send(Out::new(6, 3).uint(serial))?; // pong
                }
                (9, 1) => return Ok(()), // close
                (1, 0) => {
                    let (_obj, _code, msg) = (m.uint()?, m.uint()?, m.string()?);
                    return Err(format!("compositor error: {}", msg.unwrap_or_default()).into());
                }
                _ => {}
            }
        }
        c.flush()?;
    }
}
