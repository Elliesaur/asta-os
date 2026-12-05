//! Asta's PID 1.
//!
//! Mounts the basics, finds its settings (kernel command line and QEMU fw_cfg),
//! mounts the root partition and the seed, prepares the session environment,
//! then supervises:
//! - interactive mode: a console session (`asta console`) on each terminal
//!   line, like getty on a distribution: the main console (the kernel's
//!   /dev/console, or the one the host names) starts the coding agent at
//!   boot; the others (tty1-6 when there's a screen, serial consoles, hvc0
//!   if the VM has one) wait for Enter. Each is restarted when it exits;
//! - test mode: the native agent runs the checks, while the console session
//!   runs too (the host drives it); then sync and power off.
//!
//! No unsafe code here: the few system calls std doesn't offer come from asta-sys.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]

use asta_sys::settings::{self, Settings};
use asta_sys::{MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{chown, DirBuilderExt, PermissionsExt};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Exit codes the console session uses to ask for power off or reboot.
const EXIT_POWER_OFF: i32 = 100;
const EXIT_REBOOT: i32 = 101;

/// Where init's messages go besides the kernel log: a log line the host
/// named (fw_cfg opt/asta/log, e.g. a second serial port), if any.
static LOG_LINE: OnceLock<fs::File> = OnceLock::new();
/// Once sessions run on the terminals, init stops writing on /dev/console
/// (like a distribution's init once getty is up): it would scribble over them.
static SESSIONS_STARTED: AtomicBool = AtomicBool::new(false);
/// Set once a clean power off has begun: nothing is restarted after that.
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Log to the kernel log (/dev/kmsg), the host's log line if there is one, and
/// /dev/console until sessions start. A failed write is ignored, never a
/// panic: println! panics on write errors, and a panic in PID 1 is a kernel panic.
fn log(msg: &str) {
    if let Ok(mut k) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        // The newline ends the record (without one, the kernel holds it open
        // for a continuation and readers don't see it until the next).
        let _ = k.write_all(format!("<6>asta: {}\n", msg).as_bytes());
    }
    if let Some(mut f) = LOG_LINE.get() {
        let _ = f.write_all(format!("asta: {}\n", msg).as_bytes()); // the tty adds the CR
    } else if !SESSIONS_STARTED.load(Ordering::Relaxed) {
        let _ = writeln!(std::io::stdout().lock(), "asta: {}", msg);
    }
}

/// Mount a filesystem; true if it's mounted afterwards (EBUSY means it already was).
fn mount(source: &str, target: &str, fstype: &str, flags: usize, data: &str) -> bool {
    let _ = fs::create_dir_all(target);
    match asta_sys::mount(source, target, fstype, flags, data) {
        Ok(()) | Err(asta_sys::EBUSY) => true,
        Err(e) => {
            log(&format!("mount {} on {} failed: {}", fstype, target, e));
            false
        }
    }
}

/// Describe a raw wait status the way people read it.
fn describe(status: i32) -> String {
    let signal = status & 0x7f;
    if signal == 0 {
        format!("exit code {}", (status >> 8) & 0xff)
    } else {
        format!("killed by signal {}", signal)
    }
}

fn exit_code(status: i32) -> Option<i32> {
    (status & 0x7f == 0).then_some((status >> 8) & 0xff)
}

/// A value from QEMU's fw_cfg (`-fw_cfg name=opt/asta/<key>,string=...`).
fn fw_cfg(key: &str) -> Option<String> {
    let path = format!("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/{}/raw", key);
    fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// `name=value` from the kernel command line.
fn cmdline_value(name: &str) -> Option<String> {
    let prefix = format!("{}=", name);
    fs::read_to_string("/proc/cmdline").ok()?.split_whitespace().find_map(|w| w.strip_prefix(prefix.as_str()).map(String::from))
}

/// AstaBoot was given a request in words (asta.chat=HEX): before anything
/// starts, the boot chat (the native agent) asks a model which generation to
/// start, on Asta's console, and switches to it with `gen boot`.
fn boot_chat(egress: Option<&str>, lines: &[Line]) {
    let Some(hex) = cmdline_value("asta.chat") else { return };
    if hex.len() > 400 || hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        log("asta.chat isn't a hex string; ignored");
        return;
    }
    // On every terminal line at once: the person may be at the screen or on
    // a serial line, wherever they typed into AstaBoot.
    let mut cmd = Command::new("/asta/agent");
    cmd.args(["boot-chat", &hex])
        .args(lines.iter().map(|l| l.tty.as_str()))
        .env_clear()
        .env("PATH", "/current/bin:/usr/bin:/asta")
        .env("HOME", "/root")
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(log_stdio())
        .stderr(log_stdio());
    for (var, key) in [("ASTA_SECRET", "secret"), ("ASTA_MODEL", "model")] {
        if let Some(v) = fw_cfg(key) {
            cmd.env(var, v);
        }
    }
    if let Some(p) = egress {
        let url = format!("http://{}", p);
        cmd.env("HTTPS_PROXY", &url).env("https_proxy", &url);
    }
    match cmd.status() {
        Ok(s) if s.success() => {}
        Ok(s) => log(&format!("boot chat ended ({})", s)),
        Err(e) => log(&format!("boot chat: {}", e)),
    }
}

fn cmdline_has(flag: &str) -> bool {
    fs::read_to_string("/proc/cmdline").map(|c| c.split_whitespace().any(|w| w == flag)).unwrap_or(false)
}

/// A clean power off: ask every process to stop, give them a few seconds,
/// then sync and power off. For the power button (virt-manager's "Shut Down",
/// a PC's button), as systemd-logind or acpid would do it.
fn power_off_cleanly(why: &str) -> ! {
    stop_cleanly(why, asta_sys::POWER_OFF)
}

/// Stop every process (SIGTERM, 5 s, SIGKILL), sync, then power off or
/// restart (`cmd`). Nothing is restarted meanwhile.
fn stop_cleanly(why: &str, cmd: usize) -> ! {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    log(&format!("{}: stopping everything and {}", why, if cmd == asta_sys::RESTART { "restarting" } else { "powering off" }));
    let _ = asta_sys::kill_all(asta_sys::SIGTERM);
    std::thread::sleep(Duration::from_secs(5));
    let _ = asta_sys::kill_all(asta_sys::SIGKILL);
    shutdown(cmd)
}

/// init's control pipe, /run/asta/init.ctl (root only): "restart" or
/// "poweroff", done cleanly by init itself, which belongs to no terminal
/// session (a program that asks from a session would be killed with it
/// before it could restart the machine).
const CONTROL: &str = "/run/asta/init.ctl";

fn watch_control() {
    let _ = fs::remove_file(CONTROL);
    if let Err(e) = asta_sys::mkfifo(CONTROL, 0o600) {
        log(&format!("{}: {}", CONTROL, e));
        return;
    }
    std::thread::spawn(|| {
        use std::io::BufRead;
        // Read and write, so it never sees end-of-file between writers.
        let Ok(f) = fs::OpenOptions::new().read(true).write(true).open(CONTROL) else { return };
        for line in std::io::BufReader::new(f).lines() {
            match line.as_deref().map(str::trim) {
                Ok("restart") => stop_cleanly("restart requested", asta_sys::RESTART),
                Ok("poweroff") => stop_cleanly("power off requested", asta_sys::POWER_OFF),
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
}

/// Watch the ACPI power button(s) (input devices named "Power Button") in a
/// thread of their own, and power off cleanly when one is pressed.
/// Sound cards start muted (ALSA leaves levels to a mixer program): once
/// each card shows up (drivers probe in the background), turn its outputs
/// on at 80%. Microphones and capture stay as they are.
fn set_sound_levels() {
    std::thread::spawn(|| {
        let mut done: Vec<String> = Vec::new();
        for _ in 0..30 {
            for control in asta_sys::sound::controls() {
                if done.contains(&control) {
                    continue;
                }
                match asta_sys::sound::set_default_levels(&control) {
                    Ok(n) => log(&format!("sound: {} ready ({} output controls on)", control, n)),
                    Err(e) => log(&format!("sound: {}: {}", control, e)),
                }
                done.push(control);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

fn watch_power_button() {
    let mut buttons = Vec::new();
    for entry in fs::read_dir("/sys/class/input").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("event") {
            continue;
        }
        let label = fs::read_to_string(entry.path().join("device/name")).unwrap_or_default();
        if label.trim() == "Power Button" {
            if let Ok(f) = fs::File::open(format!("/dev/input/{}", name)) {
                buttons.push(f);
            }
        }
    }
    if buttons.is_empty() {
        return;
    }
    log(&format!("power button: watching {} device(s)", buttons.len()));
    std::thread::spawn(move || {
        use std::io::Read;
        use std::os::fd::AsFd;
        const EV_KEY: u16 = 1;
        const KEY_POWER: u16 = 116;
        loop {
            let mut fds: Vec<asta_sys::PollFd> = buttons.iter().map(|b| asta_sys::PollFd::new(b.as_fd(), asta_sys::POLLIN)).collect();
            if asta_sys::poll(&mut fds, -1).is_err() {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            let ready: Vec<usize> = fds.iter().enumerate().filter(|(_, f)| f.revents & asta_sys::POLLIN != 0).map(|(i, _)| i).collect();
            for i in ready {
                let mut ev = [0u8; 24]; // struct input_event on x86_64
                let Some(b) = buttons.get_mut(i) else { continue };
                if b.read_exact(&mut ev).is_err() {
                    continue;
                }
                let kind = u16::from_ne_bytes([ev[16], ev[17]]);
                let code = u16::from_ne_bytes([ev[18], ev[19]]);
                let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                if kind == EV_KEY && code == KEY_POWER && value == 1 {
                    power_off_cleanly("power button");
                }
            }
        }
    });
}

fn shutdown(cmd: usize) -> ! {
    asta_sys::sync();
    let e = asta_sys::reboot(cmd);
    log(&format!("power off/reboot refused: {}", e));
    // Without ACPI power-off, restart instead: QEMU runs with -no-reboot, so it exits.
    let _ = asta_sys::reboot(asta_sys::RESTART);
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// Apply the saved network settings (factory default: DHCP on eth0) and wait
/// a little for DHCP, so the agent and Claude Code start with a network.
fn network() {
    match Command::new("/asta/asta-cli").args(["apply", "--wait", "15"]).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").status() {
        Ok(s) if s.success() => {}
        Ok(s) => log(&format!("network: asta-cli apply failed ({})", s)),
        Err(e) => log(&format!("network: can't run asta-cli: {}", e)),
    }
}

/// A directory with an owner and mode, made if missing and fixed if not.
fn ensure_dir(path: &str, mode: u32, owner: (u32, u32)) {
    if let Err(e) = fs::DirBuilder::new().recursive(true).mode(mode).create(path) {
        log(&format!("{}: {}", path, e));
        return;
    }
    if let Err(e) = chown(path, Some(owner.0), Some(owner.1)) {
        log(&format!("{}: {}", path, e));
    }
    if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
        log(&format!("{}: {}", path, e));
    }
}

/// The host's log line (QEMU: a second serial port to a file), if it names
/// one: opened as soon as /sys and /dev are there, so it shows which disks
/// were chosen.
fn open_log_line() {
    if let Some(name) = fw_cfg("log").filter(|n| tty_name_ok(n)) {
        match fs::OpenOptions::new().write(true).open(format!("/dev/{}", name)) {
            Ok(f) => {
                let _ = LOG_LINE.set(f);
            }
            Err(e) => log(&format!("log line {}: {}", name, e)),
        }
    }
}

fn mount_everything() {
    mount("proc", "/proc", "proc", MS_NOSUID | MS_NODEV | MS_NOEXEC, "");
    mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NODEV | MS_NOEXEC, "");
    mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, "mode=0755");
    mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC, "gid=5,mode=0620,ptmxmode=0666");
    mount("tmpfs", "/dev/shm", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");
    mount("tmpfs", "/tmp", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");
    mount("tmpfs", "/run", "tmpfs", MS_NOSUID | MS_NODEV, "mode=0755");
    open_log_line();
    log("init up");

    // Disks can take a moment to appear (USB, NVMe): wait for Asta's root
    // partition or a live medium, a few seconds at most.
    // (A diskless test boot says so, and doesn't wait.)
    let start = Instant::now();
    let wait = if fw_cfg("diskless").is_some() { 0 } else { 8 };
    let want_live = cmdline_has("asta.live=1");
    let found = || if want_live { live_medium().is_some() } else { partition("asta-root", None).is_some() || live_medium().is_some() };
    while !found() && start.elapsed() < Duration::from_secs(wait) {
        std::thread::sleep(Duration::from_millis(200));
    }
    // Booted from the live ISO (AstaBoot there says so): the ISO, even when
    // this machine has Asta installed too.
    if want_live {
        if live() {
            log("live system (booted from the ISO): nothing is written to any disk until you run `asta install`");
            return;
        }
        log("booted from the live ISO, but it can't be found; trying the disks");
    }
    // The root partition of an installed disk, when there is one: found by
    // its GPT name on any disk (virtio, SATA, NVMe, USB), never by device name.
    let root = partition("asta-root", None);
    let mount_root = |d: &str| quiet_mount(d, "/persist", "ext4", MS_NOSUID | MS_NODEV);
    let mounted = root.as_deref().is_some_and(|d| mount_root(d) || (repair_root(d) && mount_root(d)));
    if let Some(dev) = root.as_deref().filter(|_| mounted) {
        log(&format!("root partition {} mounted on /persist", dev));
        let disk = parent_disk(dev);
        // The seed: compilers, tools and Rust, read-only on /usr (ext4 on
        // images built on the host, squashfs when installed from the ISO).
        // An upgrade can bring a newer seed: unpacked on /persist/seeds/<its
        // fingerprint>, used when this boot image was built for it (so the
        // previous image, booted as a fallback, gets the previous seed).
        let wanted = boot_seed();
        let unpacked = wanted.as_deref().map(|fp| format!("/persist/seeds/{}/usr", fp)).filter(|d| fs::metadata(format!("{}/bin/bash", d)).is_ok());
        let seed = if let Some(dir) = unpacked {
            let ok = bind_read_only(&dir, "/usr");
            if ok {
                log(&format!("seed {} mounted read-only on /usr", dir.trim_end_matches("/usr")));
            }
            ok
        } else {
            let ok = partition("asta-seed", disk.as_deref()).is_some_and(|s| quiet_mount(&s, "/usr", "ext4", MS_RDONLY | MS_NODEV) || quiet_mount(&s, "/usr", "squashfs", MS_RDONLY | MS_NODEV));
            if ok && fs::metadata("/usr/bin/bash").is_ok() {
                log("seed mounted read-only on /usr");
            }
            ok
        };
        // Seeds made since images record their fingerprint: say if it isn't
        // the one this boot image was built for.
        if let (true, Some(want), Ok(have)) = (seed, wanted.as_deref(), fs::read_to_string("/usr/share/asta/seed-fingerprint")) {
            if have.trim() != want {
                log(&format!("this boot image was built for seed {}, but the seed on /usr is {}", want.get(..16).unwrap_or(want), have.trim().get(..16).unwrap_or("?")));
            }
        }
        // The EFI partition (AstaBoot, the kernel and the boot list), root's only.
        if let Some(esp) = partition("asta-boot", disk.as_deref()) {
            if !quiet_mount(&esp, "/boot", "vfat", MS_NOSUID | MS_NODEV | MS_NOEXEC) {
                log("can't mount the EFI partition on /boot");
            }
        }
    } else if live() {
        log("live system: nothing is written to any disk until you run `asta install`");
    } else {
        log("no root partition: /persist is in RAM and is lost at power off");
    }
}

/// The partition with this GPT name (on `disk`, if given), as /dev/NAME.
fn partition(name: &str, disk: Option<&str>) -> Option<String> {
    let want = format!("PARTNAME={}", name);
    for entry in fs::read_dir("/sys/class/block").ok()?.flatten() {
        let uevent = fs::read_to_string(entry.path().join("uevent")).unwrap_or_default();
        if !uevent.lines().any(|l| l == want) || !uevent.lines().any(|l| l == "DEVTYPE=partition") {
            continue;
        }
        let dev = format!("/dev/{}", entry.file_name().to_string_lossy());
        if disk.is_none() || parent_disk(&dev).as_deref() == disk {
            return Some(dev);
        }
    }
    None
}

/// The whole disk a partition is on (its directory's parent in sysfs).
fn parent_disk(dev: &str) -> Option<String> {
    let name = dev.strip_prefix("/dev/")?;
    let real = fs::canonicalize(format!("/sys/class/block/{}", name)).ok()?;
    Some(real.parent()?.file_name()?.to_string_lossy().into_owned())
}

/// A disk holding Asta's live ISO (a CD, or a USB stick written with the
/// hybrid ISO): ISO 9660 with the volume label ASTA_LIVE.
fn live_medium() -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    for entry in fs::read_dir("/sys/class/block").ok()?.flatten() {
        if entry.path().join("partition").exists() {
            continue; // whole disks only
        }
        let dev = format!("/dev/{}", entry.file_name().to_string_lossy());
        let Ok(mut f) = fs::File::open(&dev) else { continue };
        let mut pvd = [0u8; 72];
        if f.seek(SeekFrom::Start(16 * 2048)).is_err() || f.read_exact(&mut pvd).is_err() {
            continue;
        }
        let label = String::from_utf8_lossy(pvd.get(40..72).unwrap_or(&[])).trim().to_string();
        if pvd.get(1..6) == Some(b"CD001".as_slice()) && label == "ASTA_LIVE" {
            return Some(dev);
        }
    }
    None
}

/// The seed fingerprint this boot image was built for (/etc/asta/version).
fn boot_seed() -> Option<String> {
    let text = fs::read_to_string("/etc/asta/version").ok()?;
    let fp = text.lines().find_map(|l| l.strip_prefix("seed "))?.trim();
    (fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then(|| fp.to_string())
}

/// This boot image came up: AstaBoot may try it three more times before it
/// turns to the previous one (EFI/asta/boot.txt, see AstaBoot). Not when
/// this is the previous image, or an upgrade's trial boot.
fn boot_came_up() {
    const TRIES: &str = "/boot/EFI/asta/boot.txt";
    const FULL: &str = "asta-boot 1 tries 3\n";
    if cmdline_has("asta.previous-image=1") || cmdline_value("asta.upgrade").is_some() || fs::metadata("/boot/EFI/asta").is_err() {
        return;
    }
    let now = fs::read(TRIES).unwrap_or_default();
    if now == FULL.as_bytes() {
        return;
    }
    // The usual case: only the digit differs. Write that one byte in place,
    // so the boot partition's own bookkeeping (the FAT, the directory) isn't
    // touched on an ordinary boot.
    let digit_only = now.len() == FULL.len() && now.get(..18) == FULL.as_bytes().get(..18) && now.get(19) == Some(&b'\n');
    let written = if digit_only {
        use std::io::{Seek, SeekFrom, Write};
        fs::OpenOptions::new().write(true).open(TRIES).and_then(|mut f| f.seek(SeekFrom::Start(18)).and_then(|_at| f.write_all(b"3")).and_then(|()| f.sync_all()))
    } else {
        fs::write(TRIES, FULL)
    };
    if let Err(e) = written {
        log(&format!("{}: {}", TRIES, e));
    }
    asta_sys::sync();
}

/// The root filesystem won't mount: check and repair it with the seed's
/// e2fsck (it tries the backup superblocks itself), then try again. The seed
/// partition is on /usr only while this runs.
fn repair_root(dev: &str) -> bool {
    log(&format!("the root partition {} won't mount: checking its filesystem", dev));
    let disk = parent_disk(dev);
    let seed = partition("asta-seed", disk.as_deref()).is_some_and(|s| quiet_mount(&s, "/usr", "ext4", MS_RDONLY | MS_NODEV) || quiet_mount(&s, "/usr", "squashfs", MS_RDONLY | MS_NODEV));
    if !seed {
        log("no seed partition to run e2fsck from: the root filesystem stays as it is");
        return false;
    }
    // With a damaged first superblock and a journal to replay, e2fsck's first
    // pass replays it and stops; the next pass finishes the repair.
    let check = || Command::new("/usr/bin/e2fsck").args(["-y", dev]).env_clear().env("PATH", "/usr/bin").stdin(Stdio::null()).stdout(log_stdio()).stderr(log_stdio()).status();
    let mut status = check();
    for _ in 0..2 {
        if matches!(status.as_ref().map(|s| s.code()), Ok(Some(code)) if code >= 4) {
            status = check();
        }
    }
    let _ = asta_sys::umount("/usr");
    // e2fsck: 0 clean, 1 and 2 errors corrected; 4 and up, errors left.
    match status.map(|s| s.code()) {
        Ok(Some(code)) if code < 4 => {
            log("the root filesystem was repaired");
            true
        }
        Ok(code) => {
            log(&format!("e2fsck couldn't repair the root filesystem ({:?}): boot the Asta ISO and run asta repair", code));
            false
        }
        Err(e) => {
            log(&format!("can't run e2fsck: {}", e));
            false
        }
    }
}

/// A folder on another path, read-only (a bind mount takes the read-only
/// flag only when remounted).
fn bind_read_only(source: &str, target: &str) -> bool {
    let _ = fs::create_dir_all(target);
    if let Err(e) = asta_sys::mount(source, target, "", asta_sys::MS_BIND, "") {
        log(&format!("bind {} on {} failed: {}", source, target, e));
        return false;
    }
    if let Err(e) = asta_sys::mount("", target, "", asta_sys::MS_BIND | asta_sys::MS_REMOUNT | MS_RDONLY | MS_NODEV | asta_sys::MS_NOSUID, "") {
        log(&format!("making {} read-only failed: {}", target, e));
        let _ = asta_sys::umount(target);
        return false;
    }
    true
}

fn quiet_mount(source: &str, target: &str, fstype: &str, flags: usize) -> bool {
    let _ = fs::create_dir_all(target);
    let data = if fstype == "vfat" { "umask=0077" } else { "" };
    matches!(asta_sys::mount(source, target, fstype, flags, data), Ok(()) | Err(asta_sys::EBUSY))
}

/// Booted from the ISO: mount it, put the seed on /usr, and make /persist
/// the starting state with a RAM layer on top (overlayfs).
fn live() -> bool {
    let Some(medium) = live_medium() else { return false };
    if !quiet_mount(&medium, "/run/live/cd", "iso9660", MS_RDONLY | MS_NODEV | MS_NOSUID) {
        return false;
    }
    let image = |name: &str, target: &str| -> bool {
        let Ok(file) = fs::File::open(format!("/run/live/cd/asta/{}", name)) else { return false };
        match asta_sys::attach_loop(&file) {
            Ok(dev) => quiet_mount(&dev, target, "squashfs", MS_RDONLY | MS_NODEV),
            Err(e) => {
                log(&format!("{}: {}", name, e));
                false
            }
        }
    };
    if !image("seed.sfs", "/usr") || !image("persist.sfs", "/run/live/lower") {
        log("the CD isn't an Asta live image");
        return false;
    }
    let _ = fs::create_dir_all("/run/live/rw");
    mount("tmpfs", "/run/live/rw", "tmpfs", MS_NOSUID | MS_NODEV, "mode=0755");
    let _ = fs::create_dir_all("/run/live/rw/upper");
    let _ = fs::create_dir_all("/run/live/rw/work");
    let ok = mount("overlay", "/persist", "overlay", MS_NOSUID | MS_NODEV, "lowerdir=/run/live/lower,upperdir=/run/live/rw/upper,workdir=/run/live/rw/work");
    if ok {
        let _ = fs::write("/run/asta-live", "live\n");
    }
    ok
}

/// Homes live on /persist, so logins and work survive reboots.
/// /root and /home are symlinks into it (see host/initramfs.list.in).
fn prepare_persist() {
    ensure_dir("/persist/root", 0o700, (0, 0));
    ensure_dir("/persist/home", 0o755, (0, 0));
    ensure_dir(settings::DIR, 0o700, (0, 0));
    let (s, warnings) = Settings::load();
    for w in warnings {
        log(&w);
    }
    if fs::metadata(settings::ZONEINFO).is_ok() {
        if let Err(e) = settings::apply_timezone(s.timezone.as_deref()) {
            log(&format!("time zone: {}", e));
        }
    }
}

/// Settings every session shares, for login shells too: /etc/profile reads
/// /run/asta/env. Only values init chose (fixed strings and a checked address).
fn write_session_env(egress: Option<&str>) {
    let mut env = String::from("export PATH=/current/bin:/persist/agents/bin:/usr/bin:/asta\nexport LANG=C.UTF-8\n");
    if let Some(addr) = egress {
        env.push_str(&format!(
            "export HTTPS_PROXY=http://{a} HTTP_PROXY=http://{a} https_proxy=http://{a} http_proxy=http://{a}\n\
             export NO_PROXY=10.0.2.100,localhost,127.0.0.1 no_proxy=10.0.2.100,localhost,127.0.0.1\n",
            a = addr
        ));
    }
    ensure_dir("/run/asta", 0o755, (0, 0));
    if let Err(e) = fs::write("/run/asta/env", env) {
        log(&format!("/run/asta/env: {}", e));
    }
}

/// The egress proxy's address from fw_cfg, only if it's a plain IPv4:port.
fn egress_address() -> Option<String> {
    let v = fw_cfg("egress")?;
    let (ip, port) = v.split_once(':')?;
    let ok = ip.parse::<std::net::Ipv4Addr>().is_ok() && port.parse::<u16>().is_ok();
    if !ok {
        log(&format!("ignoring a malformed egress address {:?}", v));
    }
    ok.then_some(v)
}

// ---------------------------------------------------------------- terminal lines

/// One terminal line with a console session on it, like a getty.
struct Line {
    tty: String,
    /// The main console starts the coding agent at boot; the others wait for Enter.
    main: bool,
    child: Option<Child>,
    started: Instant,
    quick_failures: u32,
}

/// A terminal name as the kernel gives it (ttyS0, tty1, hvc0): no paths.
fn tty_name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 16 && n.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A virtual terminal on the screen: tty1, tty2... (tty0 is "the current one").
fn is_vt(n: &str) -> bool {
    n.strip_prefix("tty").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the virtual terminals show anywhere: a console driver other than
/// the dummy one is bound (a framebuffer, or VGA text).
fn screen() -> bool {
    let Ok(dir) = fs::read_dir("/sys/class/vtconsole") else { return false };
    dir.flatten().any(|e| {
        let name = fs::read_to_string(e.path().join("name")).unwrap_or_default();
        let bound = fs::read_to_string(e.path().join("bind")).unwrap_or_default();
        bound.trim() == "1" && !name.contains("dummy")
    })
}

/// The kernel's consoles (console= on the command line, as registered), the
/// last one being /dev/console. tty0 means the screen: its first terminal.
fn kernel_consoles() -> Vec<String> {
    let active = fs::read_to_string("/sys/class/tty/console/active").unwrap_or_default();
    active.split_whitespace().filter(|n| tty_name_ok(n)).map(|n| if n == "tty0" { "tty1".to_string() } else { n.to_string() }).collect()
}

/// The terminal lines to run sessions on, the main one first: like a
/// distribution's getty on each VT and each serial console.
/// - main: the one the host names (fw_cfg opt/asta/console, e.g. ttyS0 when
///   QEMU's terminal is the serial port), else /dev/console (the screen on a
///   PC, unless it has no screen: then the first serial console);
/// - tty1-6 when there's a screen;
/// - every serial console the kernel has (console=ttyS0...), never a
///   serial port that isn't one (an unused UART can hang on open);
/// - hvc0, when the VM has a virtio console.
fn terminal_lines() -> Vec<String> {
    let consoles = kernel_consoles();
    let screen = screen();
    let exists = |n: &str| fs::metadata(format!("/sys/class/tty/{}", n)).is_ok() && fs::metadata(format!("/dev/{}", n)).is_ok();
    let usable = |n: &str| exists(n) && (!is_vt(n) || screen);
    let mut names: Vec<String> = Vec::new();
    let named = fw_cfg("console").filter(|n| tty_name_ok(n) && exists(n));
    let main = named
        .or_else(|| consoles.last().filter(|n| usable(n)).cloned())
        .or_else(|| consoles.iter().find(|n| !is_vt(n) && usable(n)).cloned());
    names.extend(main);
    if screen {
        names.extend((1..=6).map(|i| format!("tty{}", i)).filter(|n| exists(n)));
    }
    names.extend(consoles.into_iter().filter(|n| usable(n)));
    if exists("hvc0") {
        names.push("hvc0".into());
    }
    let mut seen = Vec::new();
    names.retain(|n| {
        let new = !seen.contains(n);
        seen.push(n.clone());
        new
    });
    names.into_iter().map(|n| format!("/dev/{}", n)).collect()
}

/// stdout/stderr for children whose output is a log: the host's log line if
/// there is one, else the kernel log (each write one record, read with
/// `cat /dev/kmsg`), never /dev/console, where it would land on a session.
fn log_stdio() -> Stdio {
    if let Some(f) = LOG_LINE.get().and_then(|f| f.try_clone().ok()) {
        return Stdio::from(f);
    }
    kmsg_pipe().and_then(|w| w.try_clone().ok()).map(Stdio::from).unwrap_or_else(Stdio::null)
}

/// A pipe into the kernel log, one record per line. Programs often write a
/// line in several pieces (Rust's eprintln! does), and each write to
/// /dev/kmsg is a record of its own: a thread joins the pieces first.
fn kmsg_pipe() -> Option<&'static std::io::PipeWriter> {
    static PIPE: OnceLock<Option<std::io::PipeWriter>> = OnceLock::new();
    PIPE.get_or_init(|| {
        let (reader, writer) = std::io::pipe().ok()?;
        fs::metadata("/dev/kmsg").ok()?;
        std::thread::spawn(move || {
            use std::io::{BufRead, Read};
            let mut lines = std::io::BufReader::new(reader);
            let mut line = Vec::new();
            loop {
                line.clear();
                match lines.by_ref().take(4096).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&line);
                let text: String = text.trim_end().chars().take(900).collect();
                // Opened per line: the kernel limits each open /dev/kmsg to
                // 10 records in 5 s, and this one carries every program's lines.
                if !text.is_empty() {
                    if let Ok(mut kmsg) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
                        let _ = kmsg.write_all(format!("<6>{}\n", text).as_bytes());
                    }
                }
            }
        });
        Some(writer)
    })
    .as_ref()
}

fn spawn_console(line: &Line, egress: Option<&str>, pause: u32, previous: Option<&str>) -> Option<Child> {
    let mut cmd = Command::new("/asta/asta");
    cmd.args(["console", &line.tty]);
    if !line.main {
        cmd.arg("--wait");
    }
    cmd.env_clear()
        .env("PATH", "/current/bin:/usr/bin:/asta")
        .env("ASTA_CONSOLE_FAILURES", line.quick_failures.to_string())
        .env("ASTA_CONSOLE_PAUSE", pause.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_stdio());
    if let Some(addr) = egress {
        cmd.env("ASTA_EGRESS", addr);
    }
    if let Some(p) = previous.filter(|_| line.main) {
        cmd.env("ASTA_CONSOLE_PREVIOUS", p);
    }
    match cmd.spawn() {
        Ok(child) => Some(child),
        Err(e) => {
            log(&format!("could not start the console session on {}: {}", line.tty, e));
            None
        }
    }
}

/// The native agent: on `tty` (the main line, for the no-seed fallback), or
/// with its output on the log line (the test runner).
fn spawn_agent(env: &[(&str, String)], tty: Option<&str>) -> Option<Child> {
    let mut cmd = Command::new("/asta/agent");
    cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str()))).env("PATH", "/current/bin:/usr/bin:/asta").env("HOME", "/persist");
    let open = |p: &str| fs::OpenOptions::new().read(true).write(true).open(p);
    match tty.map(|p| (open(p), open(p), open(p))) {
        Some((Ok(i), Ok(o), Ok(e))) => {
            cmd.stdin(i).stdout(o).stderr(e);
        }
        _ => {
            cmd.stdin(Stdio::null()).stdout(log_stdio()).stderr(log_stdio());
        }
    }
    let spawned = cmd.spawn();
    match spawned {
        Ok(child) => Some(child),
        Err(e) => {
            log(&format!("could not start the agent: {}", e));
            None
        }
    }
}

/// The service manager: runs what the current generation's spec declares.
fn spawn_services() -> Option<Child> {
    match Command::new("/asta/svc").arg("daemon").env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log_stdio()).spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            log(&format!("could not start the service manager: {}", e));
            None
        }
    }
}

/// The GUI supervisor: starts the GUI session only when it's wanted (the
/// `gui` setting, or `asta gui on|start`). Asta boots to the console.
fn spawn_gui_supervisor() -> Option<Child> {
    match Command::new("/asta/asta").arg("gui-supervisor").env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log_stdio()).spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            log(&format!("could not start the GUI supervisor: {}", e));
            None
        }
    }
}

fn pid_of(child: &Option<Child>) -> i32 {
    child.as_ref().and_then(|c| i32::try_from(c.id()).ok()).unwrap_or(-1)
}

/// The loopback interface: without it nothing can use localhost (and a DNS
/// lookup with no server configured waits instead of failing at once).
fn loopback_up() {
    use std::os::fd::AsFd;
    let result = std::net::UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| e.to_string())
        .and_then(|s| asta_sys::set_interface_up(s.as_fd(), "lo", true).map_err(|e| e.to_string()));
    if let Err(e) = result {
        log(&format!("loopback: {}", e));
    }
}

/// A stable machine id, kept on /persist (programs such as Claude Code read it).
fn machine_id() {
    let path = format!("{}/machine-id", settings::DIR);
    let valid = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let id = match fs::read_to_string(&path) {
        Ok(s) if valid(s.trim()) => s.trim().to_string(),
        _ => {
            let mut bytes = [0u8; 16];
            let read = fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
            if let Err(e) = read {
                log(&format!("machine-id: {}", e));
                return;
            }
            let id: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
            if let Err(e) = fs::write(&path, format!("{}\n", id)) {
                log(&format!("{}: {}", path, e));
            }
            id
        }
    };
    if let Err(e) = fs::write("/etc/machine-id", format!("{}\n", id)) {
        log(&format!("/etc/machine-id: {}", e));
    }
}

/// Kernel settings that close well-known local attacks: no planting
/// symlinks or hardlinks in shared folders, and no pushing keystrokes into
/// another session's terminal (TIOCSTI).
fn harden() {
    // The kernel makes the initramfs root a tmpfs with mode 1777; / is root's.
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = fs::set_permissions("/", fs::Permissions::from_mode(0o755)) {
        log(&format!("chmod /: {}", e));
    }
    // ctrl-alt-del=0: with a keyboard on the screen, Ctrl+Alt+Del is a
    // signal to init (ignored) rather than an instant reboot with no sync.
    for (path, value) in [("/proc/sys/kernel/ctrl-alt-del", "0"), ("/proc/sys/fs/protected_symlinks", "1"), ("/proc/sys/fs/protected_hardlinks", "1"), ("/proc/sys/fs/protected_regular", "2"), ("/proc/sys/fs/protected_fifos", "2"), ("/proc/sys/dev/tty/legacy_tiocsti", "0")] {
        if let Err(e) = fs::write(path, value) {
            if fs::metadata(path).is_ok() {
                log(&format!("{}: {}", path, e));
            }
        }
    }
}

/// AstaBoot started a staged upgrade (asta.upgrade=N): switch to its
/// generation now, before services start (so they start from it), on
/// probation, which keeps or undoes the upgrade. Or AstaBoot fell back to the
/// old image (asta.upgrade-failed): undo what was staged.
fn upgrade_at_boot() {
    if let Some(n) = cmdline_value("asta.upgrade").filter(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit())) {
        log(&format!("starting the upgrade: generation {} on probation", n));
        match Command::new("/asta/gen").args(["switch", &n]).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).stdout(log_stdio()).stderr(log_stdio()).status() {
            Ok(s) if s.success() => {}
            Ok(s) => log(&format!("gen switch {} failed ({})", n, s)),
            Err(e) => log(&format!("can't run gen: {}", e)),
        }
    } else if cmdline_has("asta.upgrade-failed=1") {
        log("the upgraded system didn't start: undoing the upgrade");
        let _ = Command::new("/asta/asta").args(["upgrade", "--boot-failed"]).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).stdout(log_stdio()).stderr(log_stdio()).status();
    }
    if cmdline_has("asta.previous-image=1") {
        log("the boot image didn't start, so this is the one from before the last upgrade: boot the Asta ISO and run asta repair to restore it");
    }
}

/// A generation still on probation at boot was never confirmed (perhaps it
/// crashed the machine): go back to the release before anything runs.
fn recover_generation() {
    if fs::metadata("/persist/generations").is_err() {
        return;
    }
    match Command::new("/asta/gen").arg("recover").env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).status() {
        Ok(s) if s.success() => {}
        Ok(s) => log(&format!("gen recover failed ({})", s)),
        Err(e) => log(&format!("can't run gen recover: {}", e)),
    }
    // AstaBoot's choice, if any: asta.gen=N (a confirmed generation only).
    let chosen = fs::read_to_string("/proc/cmdline").ok().and_then(|c| c.split_whitespace().find_map(|w| w.strip_prefix("asta.gen=").map(String::from)));
    let args: Vec<String> = match chosen {
        Some(n) if !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()) => vec!["boot".into(), n],
        _ => vec!["boot-list".into()],
    };
    match Command::new("/asta/gen").args(&args).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).status() {
        Ok(s) if s.success() => {}
        Ok(s) => log(&format!("gen {} failed ({})", args.join(" "), s)),
        Err(e) => log(&format!("can't run gen: {}", e)),
    }
}

fn main() {
    mount_everything();
    harden();
    loopback_up();
    if let Err(e) = asta_sys::sethostname("asta") {
        log(&format!("hostname: {}", e));
    }
    prepare_persist();
    machine_id();
    recover_generation();

    let test = cmdline_has("asta.test=1") || fw_cfg("test").is_some();
    log(&format!("mode: {}", if test { "test" } else { "interactive" }));
    network();
    let egress = egress_address();
    write_session_env(egress.as_deref());
    watch_power_button();
    set_sound_levels();
    watch_control();

    let names = terminal_lines();
    log(&format!("terminal lines: {}", if names.is_empty() { "none".to_string() } else { names.join(" ") }));
    boot_came_up();
    let mut lines: Vec<Line> = names.into_iter().enumerate().map(|(i, tty)| Line { tty, main: i == 0, child: None, started: Instant::now(), quick_failures: 0 }).collect();
    boot_chat(egress.as_deref(), &lines);

    let mut env: Vec<(&str, String)> = vec![("ASTA_MODE", if test { "test".into() } else { "interactive".into() })];
    for (var, key) in [("ASTA_SECRET", "secret"), ("ASTA_MODEL", "model"), ("ASTA_RUN", "run"), ("ASTA_CHECKS", "checks")] {
        if let Some(v) = fw_cfg(key) {
            env.push((var, v));
        }
    }
    if !env.iter().any(|(k, _)| *k == "ASTA_SECRET") {
        log("no host keyproxy: Asta's own agents use your OpenRouter key (asked for when first needed)");
    }

    // Console sessions need the seed (bash, curl to download the coding
    // agent); without it (a --dev boot) the native agent runs on the main
    // line instead.
    let has_seed = fs::metadata("/usr/bin/bash").is_ok();
    if !has_seed {
        log("no seed (/usr): no console sessions; the native agent runs on the main console");
    }

    upgrade_at_boot();
    // /persist fills its disk (a bigger disk, or one made bigger since).
    if fs::metadata("/usr/bin/resize2fs").is_ok() {
        let _ = Command::new("/asta/asta").args(["disk", "grow", "--boot"]).env_clear().env("PATH", "/usr/bin:/asta").stdin(Stdio::null()).stdout(log_stdio()).stderr(log_stdio()).status();
    }
    let mut gui = spawn_gui_supervisor();
    let mut services = spawn_services();
    if has_seed {
        for line in &mut lines {
            line.child = spawn_console(line, egress.as_deref(), 0, None);
            line.started = Instant::now();
        }
    }
    SESSIONS_STARTED.store(true, Ordering::Relaxed);
    // The native agent: the test runner in test mode (its output on the log
    // line); otherwise the interactive fallback when there's no seed.
    let main_tty = lines.first().map(|l| l.tty.clone()).unwrap_or_else(|| "/dev/console".into());
    let agent_tty = if test { None } else { Some(main_tty.as_str()) };
    let agent_supervised = !test && !has_seed;
    let mut agent = if test || agent_supervised { spawn_agent(&env, agent_tty) } else { None };
    if test && agent.is_none() {
        shutdown(asta_sys::POWER_OFF);
    }

    // One wait loop for everything: our children, and any orphans re-parented
    // to PID 1 (which would otherwise pile up as zombies). It never sleeps:
    // a pause before a restart is the restarted program's own.
    let mut agent_restarts: u32 = 0;
    let mut agent_started = Instant::now();
    loop {
        let (pid, status) = match asta_sys::wait_any() {
            Ok(r) => r,
            Err(asta_sys::EINTR) => continue,
            Err(e) => {
                // No children at all (ECHILD): nothing to supervise; idle.
                if !SHUTTING_DOWN.load(Ordering::SeqCst) {
                    log(&format!("wait: {}", e));
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        if SHUTTING_DOWN.load(Ordering::SeqCst) {
            continue; // reap only: the power-off thread finishes the job
        }
        if pid == pid_of(&agent) {
            log(&format!("agent exited ({})", describe(status)));
            if test {
                log("test finished; powering off");
                shutdown(asta_sys::POWER_OFF);
            }
            agent_restarts = if agent_started.elapsed() < Duration::from_secs(10) { agent_restarts.saturating_add(1) } else { 0 };
            if agent_restarts > 10 {
                log("the native agent keeps exiting; not restarting it");
                agent = None;
            } else {
                agent = spawn_agent(&env, agent_tty);
                agent_started = Instant::now();
            }
            continue;
        }
        if pid == pid_of(&services) {
            log(&format!("service manager exited ({}); restarting it", describe(status)));
            services = spawn_services();
            continue;
        }
        if pid == pid_of(&gui) {
            log(&format!("GUI supervisor exited ({}); restarting it", describe(status)));
            gui = spawn_gui_supervisor();
            continue;
        }
        let Some(line) = lines.iter_mut().find(|l| pid == pid_of(&l.child)) else {
            continue; // reaped an orphan
        };
        log(&format!("console session on {} exited ({})", line.tty, describe(status)));
        match exit_code(status) {
            Some(EXIT_POWER_OFF) => stop_cleanly("power off from the console menu", asta_sys::POWER_OFF),
            Some(EXIT_REBOOT) => stop_cleanly("restart from the console menu", asta_sys::RESTART),
            _ => {}
        }
        // A failure is a non-zero exit (or a signal) soon after starting, which
        // includes the restart pause and the agent's own startup. /exit is 0.
        if status != 0 && line.started.elapsed() < Duration::from_secs(60) {
            line.quick_failures = line.quick_failures.saturating_add(1);
        } else {
            line.quick_failures = 0;
        }
        // A line that can't keep a session up at all (a terminal that went
        // away) is given up on, except the main one, which backs off.
        if !line.main && line.quick_failures > 10 {
            log(&format!("giving up on {}: its session keeps failing", line.tty));
            line.child = None;
            continue;
        }
        let pause = if line.quick_failures > 5 { 30 } else { 1 };
        line.child = spawn_console(line, egress.as_deref(), pause, Some(&describe(status)));
        line.started = Instant::now();
    }
}
