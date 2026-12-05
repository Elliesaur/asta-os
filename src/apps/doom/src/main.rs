//! asta-doom: Doom in an Asta window.
//!
//!   asta-doom [--wad FILE] [ENGINE ARGS...]     e.g. asta-doom -warp 1 1
//!
//! The engine is doomgeneric (id Software's Doom source, GPL-2.0; see
//! engine/), built as a separate static program that this one carries inside
//! itself. The engine sends frames (320x200) on a pipe and reads keys from
//! another; this program shows them, twice the size, and passes the keyboard
//! on. The engine also mixes the game's sound effects and sends them on the
//! frames' pipe; a thread here plays them on the sound card (no music).
//! Game data: Freedoom (free, BSD-licensed), downloaded on first use
//! through Asta's egress proxy and checked against a pinned SHA-256, or any
//! Doom WAD given with --wad.

#![forbid(unsafe_code)]

use gui::draw::Image;
use gui::keys;
use gui::window::{Event, Window};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ENGINE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/doom-engine"));
const W: u32 = 320;
const H: u32 = 200;
const SCALE: u32 = 2;
const FRAME_BYTES: usize = 320 * 200 * 4;

const FREEDOOM_URL: &str = "https://github.com/freedoom/freedoom/releases/download/v0.13.0/freedoom-0.13.0.zip";
const FREEDOOM_SHA256: &str = "3f9b264f3e3ce503b4fb7f6bdcb1f419d93c7b546f4df3e874dd878db9688f59";
const FREEDOOM_WAD: &str = "freedoom-0.13.0/freedoom1.wad";

fn main() {
    if let Err(e) = run() {
        eprintln!("asta-doom: {}", e);
        std::process::exit(1);
    }
}

fn my_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(u32::MAX)
}

/// The data directory: ours alone (so nothing in it can be swapped under us).
fn data_dir() -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // Root's data lives where the engine (run as nobody) can read it; /root is private.
    let dir = if my_uid() == 0 {
        PathBuf::from("/persist/var/asta-doom")
    } else {
        let home = std::env::var("HOME").map_err(|_unset| "HOME isn't set")?;
        Path::new(&home).join(".local/share/asta-doom")
    };
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let m = fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
    if !m.is_dir() || m.uid() != my_uid() || m.mode() & 0o022 != 0 {
        return Err(format!("{} isn't a private directory of yours", dir.display()));
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn tool(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().map_err(|e| format!("{}: {}", program, e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{} failed: {}", program, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Freedoom's first episode, fetched once.
fn freedoom(dir: &Path) -> Result<PathBuf, String> {
    let wad = dir.join("freedoom1.wad");
    if fs::metadata(&wad).is_ok() {
        return Ok(wad);
    }
    eprintln!("asta-doom: downloading Freedoom (24 MB, once) from {}", FREEDOOM_URL);
    if std::env::var("HTTPS_PROXY").is_err() {
        if let Ok(p) = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw") {
            std::env::set_var("HTTPS_PROXY", format!("http://{}", p.trim()));
        }
    }
    let zip = dir.join("freedoom.zip.part");
    let zip_s = zip.to_string_lossy().into_owned();
    tool("/usr/bin/curl", &["-fsSL", "--max-filesize", "40000000", "-o", &zip_s, FREEDOOM_URL])?;
    let sum = tool("/usr/bin/sha256sum", &[&zip_s])?;
    if sum.split_whitespace().next() != Some(FREEDOOM_SHA256) {
        let _ = fs::remove_file(&zip);
        return Err("the Freedoom download doesn't match its pinned SHA-256".into());
    }
    let part = dir.join("freedoom1.wad.part");
    let part_s = part.to_string_lossy().into_owned();
    tool("/usr/bin/perl", &["-MIO::Uncompress::Unzip=unzip,$UnzipError", "-e", "unzip($ARGV[0] => $ARGV[1], Name => $ARGV[2], BinModeOut => 1) or die $UnzipError", &zip_s, &part_s, FREEDOOM_WAD])?;
    fs::rename(&part, &wad).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&zip);
    Ok(wad)
}

/// The engine program, written out next to the data (again only if it changed).
fn engine(dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("doom-engine");
    if fs::read(&path).map(|b| b != ENGINE).unwrap_or(true) {
        let tmp = dir.join("doom-engine.new");
        fs::write(&tmp, ENGINE).map_err(|e| format!("{}: {}", tmp.display(), e))?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// Doom's key code for a Linux key code, if Doom has one.
fn doom_key(code: u32) -> Option<u8> {
    Some(match code {
        keys::UP => 0xad,
        keys::DOWN => 0xaf,
        keys::LEFT => 0xac,
        keys::RIGHT => 0xae,
        keys::LEFT_CTRL | keys::RIGHT_CTRL => 0xa3, // fire
        57 => 0xa2,                                   // space: use
        keys::LEFT_ALT | keys::RIGHT_ALT => 0x80 + 0x38, // strafe
        keys::LEFT_SHIFT | keys::RIGHT_SHIFT => 0x80 + 0x36, // run
        keys::ENTER | keys::KP_ENTER => 13,
        keys::ESC => 27,
        keys::TAB => 9,
        keys::BACKSPACE => 0x7f,
        59..=68 => u8::try_from(code.saturating_add(0x80)).ok()?, // F1-F10
        87 | 88 => u8::try_from(code.saturating_add(0x80)).ok()?, // F11, F12
        _ => {
            let c = keys::char_for(code, false)?;
            u8::try_from(u32::from(c)).ok().filter(|b| b.is_ascii_graphic())?
        }
    })
}

fn run() -> Result<(), String> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let dir = data_dir()?;
    let wad = match args.iter().position(|a| a == "--wad") {
        Some(i) => {
            let w = args.get(i.saturating_add(1)).cloned().ok_or("--wad needs a file")?;
            args.drain(i..=i.saturating_add(1));
            PathBuf::from(w)
        }
        None => freedoom(&dir)?,
    };
    let program = engine(&dir)?;
    // Sound: the engine mixes its effects at the card's rate and sends them
    // with the frames; a thread here plays them (never the window's loop).
    let sound = asta_sys::sound::open_default(44_100, 2, 120).or_else(|_| asta_sys::sound::open_default(48_000, 2, 120)).ok();
    let mut cmd = Command::new(&program);
    cmd.arg("-iwad").arg(&wad).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped());
    if my_uid() == 0 {
        // The engine is a big C program parsing game files: never as root.
        use std::os::unix::process::CommandExt;
        const NOBODY: u32 = 65534;
        let play = dir.join("nobody");
        let _ = fs::create_dir(&play);
        let m = fs::symlink_metadata(&play).map_err(|e| e.to_string())?;
        if !m.is_dir() {
            return Err(format!("{} isn't a directory", play.display()));
        }
        std::os::unix::fs::lchown(&play, Some(NOBODY), Some(NOBODY)).map_err(|e| e.to_string())?;
        cmd.uid(NOBODY).gid(NOBODY).current_dir(&play).env_clear().env("HOME", &play);
    } else {
        cmd.current_dir(&dir).env("HOME", &dir);
    }
    let player = sound.map(|pcm| {
        cmd.env("DOOM_SOUND_RATE", pcm.rate.to_string());
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<i16>>(8);
        std::thread::spawn(move || {
            while let Ok(chunk) = rx.recv() {
                if pcm.write(&chunk).is_err() {
                    break;
                }
            }
        });
        tx
    });
    let mut child = cmd.spawn().map_err(|e| format!("{}: {}", program.display(), e))?;
    let mut keys_in = child.stdin.take().ok_or("no pipe to the engine")?;
    let mut frames = child.stdout.take().ok_or("no pipe from the engine")?;

    let (ww, wh) = (W.saturating_mul(SCALE), H.saturating_mul(SCALE));
    let mut window = Window::open("Doom (Freedoom)", "asta-doom", ww, wh)?;
    let mut img = Image::new(ww, wh);
    let mut pending: Vec<u8> = Vec::with_capacity(FRAME_BYTES.saturating_mul(2));
    let mut latest: Option<Vec<u8>> = None;
    let mut shown: u64 = 0;
    let state_path = std::env::var("ASTA_APP_STATE").ok();
    let mut buf = vec![0u8; 1 << 16];
    let result = loop {
        let mut fds = [asta_sys::PollFd::new(window.fd(), asta_sys::POLLIN), asta_sys::PollFd::new(frames.as_fd(), asta_sys::POLLIN)];
        let _ = asta_sys::poll(&mut fds, 50);
        let [wfd, ffd] = fds;
        if ffd.revents & (asta_sys::POLLIN | asta_sys::POLLHUP) != 0 {
            match frames.read(&mut buf) {
                Ok(0) | Err(_) => break Ok(()), // the engine quit
                Ok(n) => {
                    pending.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    match take_messages(&mut pending) {
                        Ok(msgs) => {
                            for m in msgs {
                                match m {
                                    Message::Frame(f) => latest = Some(f),
                                    // A full queue means the card is behind: drop, don't stall.
                                    Message::Sound(s) => {
                                        if let Some(tx) = &player {
                                            let _ = tx.try_send(s);
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
            }
        }
        if wfd.revents & asta_sys::POLLIN != 0 {
            let mut closed = false;
            for ev in window.dispatch()? {
                match ev {
                    Event::Close => closed = true,
                    Event::Key { code, pressed } => {
                        if let Some(k) = doom_key(code) {
                            if keys_in.write_all(&[u8::from(pressed), k]).is_err() {
                                closed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if closed {
                break Ok(());
            }
        }
        if window.configured() && !window.waiting_for_frame() {
            if let Some(frame) = latest.take() {
                draw(&mut img, &frame);
                window.present(&img)?;
                shown = shown.saturating_add(1);
                if shown % 35 == 1 {
                    if let Some(p) = &state_path {
                        let _ = fs::write(p, format!("frames={}\n", shown));
                    }
                }
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

enum Message {
    Frame(Vec<u8>),
    Sound(Vec<i16>),
}

/// The complete messages at the front of the engine's stream: 'F' and a
/// frame, or 'S', a little-endian u32 length and that much 16-bit stereo.
fn take_messages(pending: &mut Vec<u8>) -> Result<Vec<Message>, String> {
    const MAX_SOUND: usize = 1 << 20;
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        let rest = pending.get(at..).unwrap_or(&[]);
        match rest.first() {
            None => break,
            Some(b'F') => {
                let Some(frame) = rest.get(1..FRAME_BYTES.saturating_add(1)) else { break };
                out.push(Message::Frame(frame.to_vec()));
                at = at.saturating_add(FRAME_BYTES).saturating_add(1);
            }
            Some(b'S') => {
                let Some(len) = rest.get(1..5).map(|b| b.iter().rev().fold(0usize, |n, x| (n << 8) | usize::from(*x))) else { break };
                if len > MAX_SOUND || len % 4 != 0 {
                    return Err("the engine sent a bad sound message".into());
                }
                let Some(data) = rest.get(5..len.saturating_add(5)) else { break };
                out.push(Message::Sound(data.chunks_exact(2).map(|c| i16::from_le_bytes([c.first().copied().unwrap_or(0), c.get(1).copied().unwrap_or(0)])).collect()));
                at = at.saturating_add(len).saturating_add(5);
            }
            Some(_) => return Err("the engine's stream is out of step".into()),
        }
    }
    pending.drain(..at.min(pending.len()));
    Ok(out)
}

/// The engine's 320x200 XRGB frame, scaled up to the window.
fn draw(img: &mut Image, frame: &[u8]) {
    let w = usize::try_from(W).unwrap_or(0);
    let s = usize::try_from(SCALE).unwrap_or(1);
    let iw = w.saturating_mul(s);
    for (y, row) in frame.chunks_exact(w.saturating_mul(4)).enumerate() {
        for (x, p) in row.chunks_exact(4).enumerate() {
            let px = 0xff00_0000 | u32::from_le_bytes([p.first().copied().unwrap_or(0), p.get(1).copied().unwrap_or(0), p.get(2).copied().unwrap_or(0), 0]);
            for dy in 0..s {
                let start = y.saturating_mul(s).saturating_add(dy).saturating_mul(iw).saturating_add(x.saturating_mul(s));
                if let Some(dst) = img.px.get_mut(start..start.saturating_add(s)) {
                    dst.fill(px);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{take_messages, Message, FRAME_BYTES};

    #[test]
    fn frames_and_sound_come_apart_even_split_across_reads() {
        let mut stream = vec![b'S', 8, 0, 0, 0, 1, 0, 2, 0, 3, 0, 0xff, 0xff, b'F'];
        stream.extend(vec![7u8; FRAME_BYTES]);
        stream.extend([b'S', 4]);
        let mut pending = stream.clone();
        let msgs = take_messages(&mut pending).unwrap_or_default();
        assert_eq!(msgs.len(), 2);
        assert!(matches!(msgs.first(), Some(Message::Sound(s)) if s == &vec![1, 2, 3, -1]));
        assert!(matches!(msgs.get(1), Some(Message::Frame(f)) if f.len() == FRAME_BYTES));
        assert_eq!(pending, vec![b'S', 4]);
        let mut junk = vec![b'X'];
        assert!(take_messages(&mut junk).is_err());
    }
}
