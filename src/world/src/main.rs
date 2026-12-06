//! asta-world: software from other distributions, each in its own root.
//!
//!   asta-world create alpine NAME [--version V --sha256 HASH] [--mirror URL]
//!   asta-world create debian NAME    (for software that needs glibc, or ships only as .deb)
//!   asta-world run NAME [--gui] [--user|--root] -- PROGRAM [ARGS]   (e.g. -- apk add foot)
//!   asta-world seat-run NAME -- PROGRAM [ARGS]       a compositor (what session scripts run)
//!   asta-world session NAME -- PROGRAM [ARGS]       make NAME's program the GUI session
//!   asta-world upgrade [NAME]      the distribution's own updates, in one world or all
//!   asta-world list | delete NAME
//!
//! A world is a distribution's root filesystem in /persist/worlds/NAME/root.
//! Its programs run as root *inside the world* only:
//!
//! - own mount, PID, UTS, IPC and network namespaces (it sees only its own
//!   processes; its only way out to the network is a relay at 127.0.0.1:3128
//!   inside the world, HTTPS only: to Asta's egress proxy where the host
//!   runs one, otherwise straight out to public sites (relay.rs));
//! - a small /dev of its own (null, zero, random, its own pseudo-terminals),
//!   read-only /sys (without firmware tables) and /proc/sys;
//! - only a short allowlist of capabilities (no mounting, chroot, raw
//!   sockets, raw devices, modules, ptrace...), no new privileges, and
//!   /persist is nosuid,nodev, so nothing planted in a world gains anything.
//!
//! `--user` runs the program as an ordinary user of the world (uid 1000, home
//! /home/user) and not its root, so that a page which breaks out of a
//! browser's own sandbox isn't root over the world. With `--gui` that is the
//! default (`--root` for the exception); without it, root is, since that is
//! how packages are installed.
//!
//! `--gui` adds just the Wayland socket: the app is a window like any other.
//! A world made the GUI *session* (asta-world session) is trusted with more:
//! the display and input devices, the virtual terminals and a writable /sys
//! (udev and a seat manager need them; it is the compositor, so it sees
//! every key),
//! and its socket is Asta's /run/wayland, so Asta's own programs are its
//! windows as well.
//!
//! Downloads are checked against a pinned SHA-256 before anything is
//! unpacked. A world's disk use isn't limited (see asta-world list).

#![forbid(unsafe_code)]

mod relay;

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};

const WORLDS: &str = "/persist/worlds";
/// Alpine's current stable mini root filesystem, and its hash (from Alpine's
/// latest-releases.yaml for this release).
const ALPINE_VERSION: &str = "3.25.0";
const ALPINE_SHA256: &str = "2ca566adec81d9e0002c2a50366c3a139236bfc9b5763165fd02809613bab568";
/// Debian's minimal root: the one behind its official container image, as
/// built by Debian's developers (github.com/debuerreotype/docker-debian-artifacts,
/// pinned to one commit there and to the archive's hash).
const DEBIAN_VERSION: &str = "13.8";
const DEBIAN_COMMIT: &str = "865e49bb5782df1fa4b4c4d8d474e3583b67bfda";
const DEBIAN_SHA256: &str = "40748add9f4f6f944f334cbfc286590d6e93f60fb06f6ee7ffa1b894080ad861";
/// The certificate bundle Asta itself trusts: a new Debian root has none,
/// and apt needs one to reach its repositories over HTTPS.
const CA_BUNDLE: &str = "/usr/share/asta/cacert.pem";
/// AARNet (Australia) carries Alpine; `--mirror` picks another.
const ALPINE_MIRROR: &str = "https://mirror.aarnet.edu.au/pub/alpine";

type R<T> = Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("asta-world: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && !s.starts_with('-')
}

fn root_of(name: &str) -> R<String> {
    if !valid_name(name) {
        return Err(format!("{:?} isn't a world name (letters, digits, - and _)", name));
    }
    Ok(format!("{}/{}/root", WORLDS, name))
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i.saturating_add(1))).cloned()
}

fn dispatch(args: &[String]) -> R<u8> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let split = a.iter().position(|x| *x == "--");
    let (head, cmd) = match split {
        Some(i) => (a.get(..i).unwrap_or(&[]), a.get(i.saturating_add(1)..).unwrap_or(&[])),
        None => (&a[..], &[][..]),
    };
    match head {
        ["list"] => list(),
        ["create", "alpine", name, ..] => create_alpine(name, args),
        ["create", "debian", name] => create_debian(name),
        ["delete", name] => delete(name),
        ["upgrade"] => upgrade(None),
        ["upgrade", name] => upgrade(Some(name)),
        ["run", name, opts @ ..] if !cmd.is_empty() && !opts.contains(&"--seat") => run(name, Access::from_opts(opts), as_user(opts), cmd),
        ["seat-run", name] if !cmd.is_empty() => run(name, Access::Seat, false, cmd),
        ["enter", name, opts @ ..] if !cmd.is_empty() => enter(name, Access::from_opts(opts), opts.contains(&"--user"), cmd),
        ["session", name] if !cmd.is_empty() => session(name, cmd),
        _ => Err("usage: asta-world create alpine|debian NAME | run NAME [--gui] [--user|--root] -- PROGRAM [ARGS] | seat-run NAME -- COMPOSITOR | session NAME -- PROGRAM [ARGS] | upgrade [NAME] | list | delete NAME".into()),
    }
}

fn tool(program: &str, args: &[&str]) -> R<()> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().map_err(|e| format!("{}: {}", program, e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{} failed: {}{}", program, String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Bring a world's packages up to date with its distribution's own package
/// manager (nothing else updates what is inside a world). Software that was
/// installed from a single downloaded package, outside the distribution's
/// repositories, is not covered: that needs its vendor's repository, or
/// installing the newer package by hand.
fn upgrade(only: Option<&str>) -> R<u8> {
    let mut names: Vec<String> = match only {
        Some(n) => vec![n.to_string()],
        None => fs::read_dir(WORLDS).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| valid_name(n)).collect()).unwrap_or_default(),
    };
    names.sort();
    let mut worst = 0;
    for name in names {
        root_of(&name)?;
        let about = fs::read_to_string(format!("{}/{}/world.conf", WORLDS, name)).unwrap_or_default();
        let script = match about.split_whitespace().next() {
            Some("alpine") => "apk upgrade --no-progress",
            Some("debian") => "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get -y upgrade",
            _ => {
                eprintln!("asta-world: {} isn't a world made here (no world.conf): upgrade it with its own tools", name);
                continue;
            }
        };
        println!("== upgrading world {}", name);
        let status = Command::new("/proc/self/exe").args(["run", &name, "--", "/bin/sh", "-c", script]).status().map_err(|e| e.to_string())?;
        if !status.success() {
            eprintln!("asta-world: upgrading {} failed", name);
            worst = 1;
        }
    }
    Ok(worst)
}

fn list() -> R<u8> {
    let mut names: Vec<String> = fs::read_dir(WORLDS).map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| valid_name(n)).collect()).unwrap_or_default();
    names.sort();
    if names.is_empty() {
        println!("no worlds yet (asta-world create alpine NAME, or debian)");
    }
    for n in names {
        let about = fs::read_to_string(format!("{}/{}/world.conf", WORLDS, n)).unwrap_or_default();
        println!("{:<20} {}", n, about.lines().next().unwrap_or(""));
    }
    Ok(0)
}

/// Download a distribution's root archive (a .tar.gz), check it against its
/// pinned SHA-256, and unpack it as world `name`. Nothing is unpacked
/// unless the hash matches.
fn unpack_root(name: &str, root: &str, url: &str, file: &str, sha: &str) -> R<()> {
    private_worlds_dir()?;
    let dl = format!("{}/.downloads", WORLDS);
    fs::create_dir_all(&dl).map_err(|e| e.to_string())?;
    let path = format!("{}/{}", dl, file);
    println!("== downloading {}", url);
    tool("/usr/bin/curl", &["-fsSL", "--max-filesize", "134217728", "-o", &path, url])?;
    let sum = Command::new("/usr/bin/sha256sum").arg(&path).output().map_err(|e| e.to_string())?;
    let got: String = String::from_utf8_lossy(&sum.stdout).chars().take(64).collect();
    if got != sha {
        let _ = fs::remove_file(&path);
        return Err(format!("{} doesn't match its pinned SHA-256 (got {}); not unpacked", file, got));
    }
    println!("== verified; unpacking into {}", root);
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    if let Err(e) = tool("/usr/bin/tar", &["-xzf", &path, "-C", root, "--numeric-owner"]) {
        let _ = fs::remove_dir_all(format!("{}/{}", WORLDS, name));
        return Err(e);
    }
    Ok(())
}

/// A Debian world: apt over HTTPS through the world's relay, trusting the
/// certificates Asta trusts until Debian's own ca-certificates is installed.
fn create_debian(name: &str) -> R<u8> {
    let root = root_of(name)?;
    if fs::metadata(&root).is_ok() {
        return Err(format!("world {} already exists", name));
    }
    let file = format!("debian-{}-slim-amd64.tar.gz", DEBIAN_VERSION);
    let url = format!("https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/{}/trixie/slim/oci/blobs/rootfs.tar.gz", DEBIAN_COMMIT);
    unpack_root(name, &root, &url, &file, DEBIAN_SHA256)?;
    // Never through a symlink the archive might carry (/etc/... -> the host).
    for dir in ["etc", "etc/apt", "etc/apt/sources.list.d", "etc/apt/apt.conf.d"] {
        real_dir(&format!("{}/{}", root, dir))?;
    }
    let sources = "Types: deb\nURIs: https://deb.debian.org/debian\nSuites: trixie trixie-updates\nComponents: main\nSigned-By: /usr/share/keyrings/debian-archive-keyring.pgp\n\n\
                   Types: deb\nURIs: https://deb.debian.org/debian-security\nSuites: trixie-security\nComponents: main\nSigned-By: /usr/share/keyrings/debian-archive-keyring.pgp\n";
    write_new(&format!("{}/etc/apt/sources.list.d/debian.sources", root), sources)?;
    let bundle = fs::read_to_string(CA_BUNDLE).map_err(|e| format!("{}: {}", CA_BUNDLE, e))?;
    write_new(&format!("{}/etc/apt/asta-ca.pem", root), &bundle)?;
    // Recommended packages are left out: worlds stay as small as what was asked for.
    write_new(&format!("{}/etc/apt/apt.conf.d/90asta", root), "Acquire::https::CAInfo \"/etc/apt/asta-ca.pem\";\nAPT::Install-Recommends \"false\";\n")?;
    write_new(&format!("{}/etc/resolv.conf", root), "# No DNS: the proxy at HTTPS_PROXY resolves names, outside the world.\n")?;
    fs::write(format!("{}/{}/world.conf", WORLDS, name), format!("debian {}\n", DEBIAN_VERSION)).map_err(|e| e.to_string())?;
    println!("== world {} ready: asta-world run {} -- apt update, then -- apt install PACKAGE", name, name);
    Ok(0)
}

fn create_alpine(name: &str, args: &[String]) -> R<u8> {
    let root = root_of(name)?;
    if fs::metadata(&root).is_ok() {
        return Err(format!("world {} already exists", name));
    }
    let version = flag(args, "--version").unwrap_or_else(|| ALPINE_VERSION.into());
    let sha = flag(args, "--sha256").unwrap_or_else(|| ALPINE_SHA256.into());
    let mirror = flag(args, "--mirror").unwrap_or_else(|| ALPINE_MIRROR.into());
    if version != ALPINE_VERSION && flag(args, "--sha256").is_none() {
        return Err(format!("for Alpine {} give its --sha256 (from Alpine's latest-releases.yaml); only {} is pinned", version, ALPINE_VERSION));
    }
    let ok_text = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "./:-_".contains(c));
    if !version.chars().all(|c| c.is_ascii_digit() || c == '.') || !(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())) || !mirror.starts_with("https://") || !ok_text(&mirror) {
        return Err("bad --version, --sha256 or --mirror (https only)".into());
    }
    let branch: String = version.split('.').take(2).collect::<Vec<_>>().join(".");
    let file = format!("alpine-minirootfs-{}-x86_64.tar.gz", version);
    let url = format!("{}/v{}/releases/x86_64/{}", mirror, branch, file);
    unpack_root(name, &root, &url, &file, &sha)?;
    // Never through a symlink the archive might carry (/etc/... -> the host).
    real_dir(&format!("{}/etc", root))?;
    real_dir(&format!("{}/etc/apk", root))?;
    write_new(&format!("{}/etc/apk/repositories", root), &format!("{m}/v{b}/main\n{m}/v{b}/community\n", m = mirror, b = branch))?;
    write_new(&format!("{}/etc/resolv.conf", root), "# No DNS: the proxy at HTTPS_PROXY resolves names, outside the world.\n")?;
    fs::write(format!("{}/{}/world.conf", WORLDS, name), format!("alpine {}\n", version)).map_err(|e| e.to_string())?;
    println!("== world {} ready: asta-world run {} -- apk add PACKAGE", name, name);
    Ok(0)
}

fn delete(name: &str) -> R<u8> {
    let root = root_of(name)?;
    use std::os::fd::AsFd;
    if fs::metadata(&root).is_err() {
        return Err(format!("no world {}", name));
    }
    // A running world holds its lock (shared); deleting needs it alone.
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(format!("{}/{}/lock", WORLDS, name)).map_err(|e| format!("lock: {}", e))?;
    if asta_sys::flock(lock.as_fd(), true, false).is_err() {
        return Err(format!("world {} is in use", name));
    }
    fs::remove_dir_all(format!("{}/{}", WORLDS, name)).map_err(|e| e.to_string())?;
    println!("world {} deleted", name);
    Ok(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    /// Console programs.
    Plain,
    /// Plus the Wayland socket: GUI apps.
    Gui,
    /// Plus display and input devices: a compositor (the GUI session).
    Seat,
}

impl Access {
    fn flag(self) -> &'static str {
        match self {
            Access::Plain => "--plain",
            Access::Gui => "--gui",
            Access::Seat => "--seat",
        }
    }

    fn from_opts(opts: &[&str]) -> Access {
        if opts.contains(&"--seat") {
            Access::Seat
        } else if opts.contains(&"--gui") {
            Access::Gui
        } else {
            Access::Plain
        }
    }
}

/// Where Asta's egress proxy is (host:port), as the VM was told.
fn egress_addr() -> Option<String> {
    if let Ok(a) = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw") {
        return Some(a.trim().to_string());
    }
    let p = std::env::var("HTTPS_PROXY").ok()?;
    Some(p.trim_start_matches("http://").trim_end_matches('/').to_string())
}

/// Whether a `run` is as the world's ordinary user: asked for, or a GUI
/// program that wasn't asked to be root.
fn as_user(opts: &[&str]) -> bool {
    opts.contains(&"--user") || opts.contains(&"--gui") && !opts.contains(&"--root")
}

/// Copy one tunnel both ways until either side closes.
pub(crate) fn splice(a: std::net::TcpStream, b: std::net::TcpStream) {
    let (Ok(a2), Ok(b2)) = (a.try_clone(), b.try_clone()) else { return };
    let up = std::thread::spawn(move || {
        let (mut from, mut to) = (a, b2);
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
    let (mut from, mut to) = (b, a2);
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
}

/// /persist/worlds is root's alone: other users can't read or plant
/// anything in worlds.
fn private_worlds_dir() -> R<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(WORLDS).map_err(|e| format!("{}: {}", WORLDS, e))?;
    fs::set_permissions(WORLDS, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {}", WORLDS, e))
}

/// `path` is a directory itself, not a symlink to one.
fn real_dir(path: &str) -> R<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("{} isn't a plain directory (a symlink?); refusing to use this world", path)),
        Err(e) => Err(format!("{}: {}", path, e)),
    }
}

/// Replace a file without following a symlink at its name.
fn write_new(path: &str, text: &str) -> R<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() || m.is_dir() => {
            fs::remove_file(path).map_err(|e| format!("{}: {}", path, e))?;
        }
        Ok(_) => fs::remove_file(path).map_err(|e| format!("{}: {}", path, e))?,
        Err(_) => {}
    }
    fs::OpenOptions::new().write(true).create_new(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes())).map_err(|e| format!("{}: {}", path, e))
}

/// Run a program in a world. This process makes the namespaces and serves
/// the world's network relay; `asta-world enter` (re-run as PID 1 of the new
/// PID namespace) builds the world's view of the system and becomes the program.
fn run(name: &str, access: Access, user: bool, cmd: &[&str]) -> R<u8> {
    use std::os::fd::AsFd;
    let root = root_of(name)?;
    if fs::metadata(format!("{}/etc", root)).is_err() {
        return Err(format!("no world {} (asta-world list)", name));
    }
    private_worlds_dir()?;
    // Held while the world runs, so `delete` can tell it's in use.
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(format!("{}/{}/lock", WORLDS, name)).map_err(|e| format!("lock: {}", e))?;
    asta_sys::flock(lock.as_fd(), false, false).map_err(|e| format!("world {} is being deleted ({})", name, e))?;
    // The relay thread starts before the new network namespace exists, so it
    // stays outside and can reach the network; it serves a listener made
    // inside. Where the host runs an egress proxy, every connection is
    // handed to it; where there is none, the checks are made here (relay.rs).
    let (tx, rx) = std::sync::mpsc::channel::<std::net::TcpListener>();
    let egress = egress_addr();
    let own = if egress.is_none() { relay::own_networks() } else { Vec::new() };
    std::thread::spawn(move || {
        let Ok(listener) = rx.recv() else { return };
        let own = std::sync::Arc::new(own);
        let live = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for conn in listener.incoming().flatten() {
            if live.load(std::sync::atomic::Ordering::Relaxed) >= 32 {
                continue; // dropped: too many tunnels at once
            }
            let out = match &egress {
                Some(egress) => match std::net::TcpStream::connect(egress) {
                    Ok(out) => Some(out),
                    Err(_) => continue,
                },
                None => None,
            };
            let (live, own) = (live.clone(), own.clone());
            live.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::thread::spawn(move || {
                match out {
                    Some(out) => splice(conn, out),
                    None => relay::serve(conn, &own),
                }
                live.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            });
        }
    });
    let e = |what: &str, err: asta_sys::Errno| format!("{}: {}", what, err);
    use asta_sys::{CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID, CLONE_NEWUTS};
    asta_sys::unshare(CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID | CLONE_NEWNET).map_err(|x| e("unshare", x))?;
    asta_sys::make_private("/").map_err(|x| e("mount propagation", x))?;
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|x| format!("loopback: {}", x))?;
    asta_sys::set_interface_up(probe.as_fd(), "lo", true).map_err(|x| e("loopback", x))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:3128").map_err(|x| format!("relay: {}", x))?;
    let _ = tx.send(listener);
    if access == Access::Seat {
        // A terminal of its own to draw on, as Asta's compositor takes one:
        // the world's seat manager finds it shown and free.
        if let Ok(tty0) = fs::OpenOptions::new().read(true).write(true).open("/dev/tty0") {
            if let Ok(n) = asta_sys::vt_free(tty0.as_fd()) {
                let _ = asta_sys::vt_switch(tty0.as_fd(), n);
            }
        }
    }
    let status = Command::new("/proc/self/exe").arg("enter").arg(name).arg(access.flag()).args(user.then_some("--user")).arg("--").args(cmd).status().map_err(|x| format!("entering world {}: {}", name, x))?;
    drop(lock);
    Ok(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1))
}

/// The capabilities a world's root keeps (all others leave the bounding
/// set): file ownership and permissions inside its tree, switching users,
/// signalling its own processes, binding low ports, and setting file
/// capabilities (inert: /persist is nosuid).
const KEPT_CAPS: &[u32] = &[
    0,  // CHOWN
    1,  // DAC_OVERRIDE
    3,  // FOWNER
    4,  // FSETID
    5,  // KILL (its own PID namespace only)
    6,  // SETGID
    7,  // SETUID
    8,  // SETPCAP
    10, // NET_BIND_SERVICE (its own network namespace)
    29, // AUDIT_WRITE
    31, // SETFCAP
];

/// Device files every world gets, bound read-only from the real /dev (the
/// devices still work; their permissions can't be changed).
const DEVICES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];
/// And a GUI session world: the display and input devices.
const SEAT_DEVICES: &[&str] = &["dri", "input", "fb0", "tty0", "tty1", "tty2", "tty3", "tty4", "tty5", "tty6", "tty7", "tty8", "tty9", "tty10", "tty11", "tty12"];

/// Inside the new namespaces, as their PID 1: build the world's view of
/// the system, lock it down, and become the program.
/// The world's ordinary user (`--user`).
const USER_ID: u32 = 1000;

fn enter(name: &str, access: Access, user: bool, cmd: &[&str]) -> R<u8> {
    if std::process::id() != 1 {
        return Err("enter is asta-world's own step (use asta-world run)".into());
    }
    let root = root_of(name)?;
    use asta_sys::{MS_BIND, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY, MS_REC, MS_REMOUNT};
    let e = |what: &str, err: asta_sys::Errno| format!("{}: {}", what, err);
    let _ = asta_sys::sethostname(name);
    let at = |p: &str| format!("{}/{}", root, p);
    let bind = |from: &str, to: &str, extra: usize| -> R<()> {
        asta_sys::mount(from, to, "", MS_BIND, "").map_err(|x| e(to, x))?;
        asta_sys::mount("", to, "", MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID | extra, "").map_err(|x| e(to, x))
    };
    let last_cap: u32 = fs::read_to_string("/proc/sys/kernel/cap_last_cap").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(63);
    // The world's tree is the world's: never follow a symlink in it to
    // create or mount something on the host.
    real_dir(&root)?;
    for d in ["proc", "sys", "dev", "tmp", "run"] {
        if fs::symlink_metadata(at(d)).is_err() {
            fs::create_dir(at(d)).map_err(|x| format!("{}: {}", at(d), x))?;
        }
        real_dir(&at(d))?;
    }
    // /proc for this PID namespace only, with the kernel's knobs read-only.
    asta_sys::mount("proc", &at("proc"), "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, "").map_err(|x| e("/proc", x))?;
    // (proc/sys must be there and read-only: fail closed.)
    bind(&at("proc/sys"), &at("proc/sys"), MS_NODEV | MS_NOEXEC)?;
    for p in ["proc/sysrq-trigger", "proc/irq", "proc/bus", "proc/acpi"] {
        if fs::metadata(at(p)).is_ok() {
            bind(&at(p), &at(p), MS_NODEV | MS_NOEXEC)?;
        }
    }
    // /sys read-only, without the firmware tables (QEMU's fw_cfg holds this
    // VM's keyproxy secret).
    if access == Access::Seat {
        // Writable: udev asks the kernel to announce its devices again
        // (udevadm trigger), which is how libinput finds the keyboard.
        asta_sys::mount("/sys", &at("sys"), "", MS_BIND, "").map_err(|x| e("/sys", x))?;
        asta_sys::mount("", &at("sys"), "", MS_BIND | MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOEXEC, "").map_err(|x| e("/sys", x))?;
    } else {
        bind("/sys", &at("sys"), MS_NODEV | MS_NOEXEC)?;
    }
    if fs::metadata(at("sys/firmware")).is_ok() {
        asta_sys::mount("tmpfs", &at("sys/firmware"), "tmpfs", MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC, "size=4k,mode=0555").map_err(|x| e("/sys/firmware", x))?;
    }
    // A small /dev of its own: no disks, no memory, no kernel log.
    asta_sys::mount("tmpfs", &at("dev"), "tmpfs", MS_NOSUID | MS_NOEXEC, "mode=0755,size=1m").map_err(|x| e("/dev", x))?;
    let seat: &[&str] = if access == Access::Seat { SEAT_DEVICES } else { &[] };
    for dev in DEVICES.iter().chain(seat.iter()) {
        let from = format!("/dev/{}", dev);
        let Ok(meta) = fs::metadata(&from) else { continue };
        let to = at(&format!("dev/{}", dev));
        if meta.is_dir() {
            fs::create_dir_all(&to).map_err(|x| x.to_string())?;
            asta_sys::mount(&from, &to, "", MS_BIND | MS_REC, "").map_err(|x| e(&to, x))?;
            asta_sys::mount("", &to, "", MS_BIND | MS_REMOUNT | MS_RDONLY | MS_NOSUID, "").map_err(|x| e(&to, x))?;
        } else {
            fs::write(&to, "").map_err(|x| format!("{}: {}", to, x))?;
            bind(&from, &to, 0)?;
        }
    }
    // Its own pseudo-terminals: it can't open anyone else's.
    fs::create_dir_all(at("dev/pts")).map_err(|x| x.to_string())?;
    asta_sys::mount("devpts", &at("dev/pts"), "devpts", MS_NOSUID | MS_NOEXEC, "newinstance,ptmxmode=0666,mode=0620").map_err(|x| e("/dev/pts", x))?;
    let _ = std::os::unix::fs::symlink("pts/ptmx", at("dev/ptmx"));
    fs::create_dir_all(at("dev/shm")).map_err(|x| x.to_string())?;
    asta_sys::mount("tmpfs", &at("dev/shm"), "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777").map_err(|x| e("/dev/shm", x))?;
    for (link, to) in [("dev/fd", "/proc/self/fd"), ("dev/stdin", "/proc/self/fd/0"), ("dev/stdout", "/proc/self/fd/1"), ("dev/stderr", "/proc/self/fd/2")] {
        let _ = std::os::unix::fs::symlink(to, at(link));
    }
    asta_sys::mount("tmpfs", &at("tmp"), "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777").map_err(|x| e("/tmp", x))?;
    asta_sys::mount("tmpfs", &at("run"), "tmpfs", MS_NOSUID | MS_NODEV, "mode=0755").map_err(|x| e("/run", x))?;
    if access == Access::Seat {
        // The world's own compositor makes its socket here, in Asta's own
        // /run/wayland: Asta's programs outside the world (asta-term with
        // the coding agent in it) are its windows too.
        use std::os::unix::fs::DirBuilderExt;
        let _ = fs::DirBuilder::new().mode(0o700).create("/run/wayland");
        fs::create_dir_all(at("run/wayland")).map_err(|x| x.to_string())?;
        // Writable (the compositor creates its socket), unlike other binds.
        asta_sys::mount("/run/wayland", &at("run/wayland"), "", MS_BIND, "").map_err(|x| e("/run/wayland", x))?;
        asta_sys::mount("", &at("run/wayland"), "", MS_BIND | MS_REMOUNT | MS_NOSUID | MS_NODEV, "").map_err(|x| e("/run/wayland", x))?;
    }
    if access == Access::Gui {
        // Only the socket, read-only: the world can connect, but can't
        // replace it or touch anything else of the compositor's.
        // It gets a name of its own in the world's runtime directory, so a
        // compositor run inside the world (a desktop in one Asta window:
        // sway, or cage around a single app) is free to serve wayland-0.
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(at("run/user")).map_err(|x| x.to_string())?;
        fs::write(at("run/user/wayland-asta"), "").map_err(|x| x.to_string())?;
        bind("/run/wayland/wayland-0", &at("run/user/wayland-asta"), MS_NODEV | MS_NOEXEC)?;
        if user {
            std::os::unix::fs::chown(at("run/user"), Some(USER_ID), Some(USER_ID)).map_err(|x| x.to_string())?;
        }
    }
    if user {
        // Its home, made once and never through a symlink the world planted.
        real_dir(&at("home")).or_else(|_missing| fs::create_dir(at("home")).map_err(|x| x.to_string()))?;
        if real_dir(&at("home/user")).is_err() {
            fs::create_dir(at("home/user")).map_err(|x| format!("/home/user: {}", x))?;
            std::os::unix::fs::chown(at("home/user"), Some(USER_ID), Some(USER_ID)).map_err(|x| x.to_string())?;
        }
        // Programs look the user up by number (D-Bus refuses to start
        // otherwise): give it a name, unless the world already has one.
        for (file, line) in [("etc/passwd", "user:x:1000:1000:user:/home/user:/bin/sh\n"), ("etc/group", "user:x:1000:\n")] {
            let path = at(file);
            let plain = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
            let text = fs::read_to_string(&path).unwrap_or_default();
            if plain && !text.lines().any(|l| l.split(':').nth(2) == Some("1000")) {
                let sep = if text.ends_with('\n') || text.is_empty() { "" } else { "\n" };
                fs::write(&path, format!("{}{}{}", text, sep, line)).map_err(|x| format!("/{}: {}", file, x))?;
            }
        }
    }
    std::os::unix::fs::chroot(&root).map_err(|x| format!("chroot: {}", x))?;
    std::env::set_current_dir("/").map_err(|x| x.to_string())?;
    for cap in 0..=last_cap.min(63) {
        // A session world's seat manager takes the terminal's keyboard and
        // screen from the text console (SYS_TTY_CONFIG); no other world may.
        if KEPT_CAPS.contains(&cap) || access == Access::Seat && cap == 26 {
            continue;
        }
        // A capability this kernel doesn't know (EINVAL) can't be held anyway.
        match asta_sys::drop_bounding_capability(cap) {
            Ok(()) | Err(asta_sys::Errno(22)) => {}
            Err(x) => return Err(format!("dropping capability {}: {}", cap, x)),
        }
    }
    asta_sys::clear_ambient_capabilities().map_err(|x| e("ambient capabilities", x))?;
    asta_sys::set_no_new_privs().map_err(|x| e("no_new_privs", x))?;
    asta_sys::cloexec_from(3).map_err(|x| e("close_range", x))?;
    let (program, args) = cmd.split_first().ok_or("nothing to run")?;
    let mut c = Command::new(program);
    let proxy = "http://127.0.0.1:3128";
    c.args(args).env_clear().env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin").env("HOME", if user { "/home/user" } else { "/root" }).env("TERM", std::env::var("TERM").unwrap_or_else(|_unset| "xterm-256color".into()));
    c.env("HTTPS_PROXY", proxy).env("https_proxy", proxy).env("HTTP_PROXY", proxy).env("http_proxy", proxy);
    if user {
        // Root's extra groups are dropped with it.
        c.uid(USER_ID).gid(USER_ID).env("USER", "user").env("LOGNAME", "user").current_dir("/home/user");
    }
    if let Ok(v) = std::env::var("LANG") {
        c.env("LANG", v);
    }
    match access {
        Access::Gui => {
            c.env("WAYLAND_DISPLAY", "wayland-asta").env("XDG_RUNTIME_DIR", "/run/user");
            // No graphics card reaches a world: draw in software, and a
            // compositor run in the world draws into one Asta window.
            c.env("LIBGL_ALWAYS_SOFTWARE", "1").env("WLR_RENDERER", "pixman").env("WLR_BACKENDS", "wayland");
        }
        Access::Seat => {
            c.env("XDG_RUNTIME_DIR", "/run/wayland");
        }
        Access::Plain => {}
    }
    Err(format!("{}: {}", program, c.exec()))
}

/// A GUI session from a world: a small script asta's GUI supervisor can run
/// as gui-session, giving the world's program the screen and input.
fn session(name: &str, cmd: &[&str]) -> R<u8> {
    root_of(name)?;
    let quoted: Vec<String> = cmd.iter().map(|w| format!("'{}'", w.replace('\'', "'\\''"))).collect();
    let script = format!("#!/usr/bin/bash\n# The GUI session from world {n} (made by asta-world session).\nexec /current/bin/asta-world seat-run {n} -- {c}\n", n = name, c = quoted.join(" "));
    let path = format!("{}/{}/session", WORLDS, name);
    fs::write(&path, script).map_err(|e| format!("{}: {}", path, e))?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    println!("Made {}. Use it as the GUI:\n  asta set gui-session {}\n  asta gui stop; asta gui start\nThen, for the coding agent in a window there, from a text terminal (Ctrl+Alt+F1):\n  asta-term -- claude &", path, path);
    Ok(0)
}
