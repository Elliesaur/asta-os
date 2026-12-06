//! `asta`: Asta's console session and small system commands.
//!
//!   asta console TTY [--wait]   run the session on TTY (init starts one per
//!                           terminal line; --wait: only once Enter is pressed)
//!   asta resize             ask the terminal for its size and tell the kernel
//!   asta set KEY VALUE      change a setting (agent, claude-root, timezone, ...)
//!   asta settings           show the settings
//!   asta agent list|use NAME   the coding agents Asta can download, and which one the console runs
//!   asta clip copy|paste    the GUI's clipboard (shared with the host): copy stdin, print it
//!   asta upgrade            install a newer Asta, keeping this machine's changes (see upgrade.rs)
//!   asta remote set URL     keep /src's history in your own git repository (see remote.rs)
//!   asta disk grow          let /persist fill its disk (init does it at boot)
//!   asta play FILE.wav      play a sound (--tone: a test tone)
//!
//! Also answers to the name `resize`.
//!
//! The console session never supervises anything: it sets the terminal up,
//! asks the first-boot questions (which coding agent, root or not, time zone),
//! downloads the chosen agent if it isn't installed, drops privileges if it
//! shouldn't be root, then *becomes* it (exec). init restarts it when it exits.
//! That keeps Ctrl-C going to the agent, and keeps this program out of PID 1.

#![forbid(unsafe_code)]

mod agents;
mod clip;
mod disk;
mod play;
mod remote;
mod repair;
mod seed;
mod upgrade;

use asta_sys::settings::{self, Settings};
use asta_sys::{Termios, WinSize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{chown, DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Exit codes init understands from the console session.
const EXIT_POWER_OFF: u8 = 100;
const EXIT_REBOOT: u8 = 101;

/// The unprivileged user Claude Code runs as when it isn't root.
const CLAUDE_UID: u32 = 1000;
const CLAUDE_GID: u32 = 1000;
const CLAUDE_HOME: &str = "/home/claude";

/// How many quick failures in a row before the console falls back to bash.
const MAX_QUICK_FAILURES: u32 = 3;

/// On a screen terminal: no copy and paste there (a VM's window can't paste
/// into it either), and signing in to an agent means copying a long link out
/// and a code back in.
const SCREEN_HINT: &str = "\nTip: this screen can't copy or paste. To sign in to your coding agent (a long link out,\n\
a code back in), use a serial console (in virt-manager: View > Consoles > Serial 1, click\n\
in it and press Enter, even if it looks blank) or the GUI's terminal (asta gui start):\n\
drag to copy, Ctrl+Shift+V to paste.\n";

/// On the live ISO: say so, and how to install (with the disks there are).
fn live_hint() -> Option<String> {
    fs::metadata("/run/asta-live").ok()?;
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut disks = Vec::new();
    for entry in fs::read_dir("/sys/block").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = ["vd", "sd", "nvme", "mmcblk"].iter().any(|p| name.starts_with(p));
        // Not the live medium itself (mounted), nor anything else in use.
        if !kind || mounts.lines().any(|l| l.starts_with(&format!("/dev/{}", name))) {
            continue;
        }
        let sectors: u64 = fs::read_to_string(entry.path().join("size")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        if sectors > 0 {
            disks.push(format!("/dev/{} ({} GiB)", name, sectors >> 21));
        }
    }
    let list = if disks.is_empty() { "none found: add a disk to install onto".to_string() } else { disks.join(", ") };
    Some(format!(
        "\nThis is the live system: nothing is saved to any disk. To install Asta onto an\n\
         empty disk (everything on it is replaced), run: asta install DISK, then reboot.\n\
         To fix an installed Asta that won't start, keeping its data: asta repair DISK\n\
         Disks here: {}\n",
        list
    ))
}

/// One console at a time asks the first-boot questions and installs agents.
const SETUP_LOCK: &str = "/run/asta/console-setup.lock";

/// TERM for this console's programs: `linux` on a screen terminal (when the
/// seed has its terminfo entry), else xterm-256color (serial terminals are
/// almost always a terminal emulator at the other end).
static TERM: OnceLock<&'static str> = OnceLock::new();

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let name = args.first().and_then(|a| a.rsplit('/').next()).unwrap_or("asta");
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let result = match (name, rest.as_slice()) {
        ("resize", []) | (_, ["resize"]) => resize_stdin(),
        (_, ["console", tty]) => console(tty, false),
        (_, ["console", tty, "--wait"]) => console(tty, true),
        (_, ["run-tty", tty, cols, rows, "--", program, args @ ..]) => run_tty(tty, cols, rows, program, args),
        (_, ["set", key, value]) => set(key, value),
        (_, ["settings"]) => show_settings(),
        (_, ["gui", what]) => gui(what),
        (_, ["install", disk, flags @ ..]) => install(disk, flags),
        (_, ["repair", disk, flags @ ..]) => repair::run(disk, flags),
        (_, ["boot", "retry"]) => boot_retry(),
        (_, ["restart" | "reboot"]) => power("restart"),
        (_, ["poweroff" | "shutdown"]) => power("poweroff"),
        (_, ["gui-supervisor"]) => gui_supervisor(),
        (_, ["agent", "list"]) => agent_list(),
        (_, ["agent", "use", name]) => agent_use(name),
        (_, ["clip", "copy"]) => clip::copy(),
        (_, ["clip", "paste"]) => clip::paste(),
        (_, ["clip", "serve"]) => clip::serve(),
        (_, ["upgrade", rest @ ..]) => upgrade::main(rest),
        (_, ["remote", rest @ ..]) => remote::main(rest),
        (_, ["disk", rest @ ..]) => disk::main(rest),
        (_, ["play", rest @ ..]) => play::main(rest),
        _ => {
            eprintln!("usage: asta gui on|off|start|stop|status | asta agent list|use NAME | asta clip copy|paste | asta upgrade [--status] | asta remote [set URL|push|restore URL|off] | asta disk grow | asta play FILE.wav|--tone | asta set KEY VALUE | asta settings | asta install DISK [--yes] [--keep-home] | asta repair DISK [--yes] | asta boot retry | asta restart | asta poweroff | asta resize");
            for (k, what) in settings::KEYS {
                eprintln!("  {:12} {}", k, what);
            }
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("asta: {}", e);
            ExitCode::FAILURE
        }
    }
}

// ---------------------------------------------------------------- coding agents

fn agent_list() -> Result<u8, String> {
    let (s, _) = Settings::load();
    let current = s.agent.unwrap_or_default();
    for a in agents::registry()? {
        let mark = if a.name == current { "*" } else { " " };
        let state = if a.installed() { "installed" } else { "not installed" };
        println!("{} {:<12} {:<10} {:<14} {}", mark, a.name, a.version, state, a.title);
    }
    println!("{} {:<12} {:<10} {:<14} no coding agent: a root shell", if current == "shell" { "*" } else { " " }, "shell", "-", "-");
    println!("(* is what the console runs; change it with: asta agent use NAME)");
    Ok(0)
}

/// Choose the console's agent, installing it now (root) if needed.
fn agent_use(name: &str) -> Result<u8, String> {
    if name != "shell" {
        let a = agents::find(name)?;
        if !a.installed() {
            let mut out = OpenOptions::new().write(true).open("/dev/tty").or_else(|_| OpenOptions::new().write(true).open("/dev/null")).map_err(|e| e.to_string())?;
            agents::install(&a, &mut out)?;
        }
    }
    let (mut s, _) = Settings::load();
    s.set("agent", name)?;
    s.save()?;
    println!("The console runs {} from its next start (/exit, or reboot).", name);
    Ok(0)
}

// ---------------------------------------------------------------- settings

fn set(key: &str, value: &str) -> Result<u8, String> {
    let (mut s, warnings) = Settings::load();
    for w in warnings {
        eprintln!("asta: {}", w);
    }
    s.set(key, value)?;
    s.save()?;
    if key == "timezone" {
        settings::apply_timezone(s.timezone.as_deref())?;
    }
    println!("{} = {}", key, value);
    if key == "claude-root" {
        println!("Applies the next time Claude Code starts (exit it with /exit).");
    }
    Ok(0)
}

fn show_settings() -> Result<u8, String> {
    let (s, warnings) = Settings::load();
    for w in warnings {
        eprintln!("asta: {}", w);
    }
    print!("{}", s.render());
    Ok(0)
}

// ---------------------------------------------------------------- the GUI (off until asked for)

const GUI_REQUEST: &str = "/run/asta/gui.request";
const GUI_STATUS: &str = "/run/asta/gui.status";

/// on/off: change the boot setting and start/stop now; start/stop: just now.
fn gui(what: &str) -> Result<u8, String> {
    let now = match what {
        "on" | "start" => "on",
        "off" | "stop" => "off",
        "status" => {
            let status = fs::read_to_string(GUI_STATUS).unwrap_or_else(|_missing| "off\n".into());
            print!("{}", status);
            return Ok(0);
        }
        _ => return Err("usage: asta gui on|off|start|stop|status".into()),
    };
    if what == "on" || what == "off" {
        let (mut s, _) = Settings::load();
        s.gui = Some(what == "on");
        s.save()?;
    }
    fs::create_dir_all("/run/asta").map_err(|e| e.to_string())?;
    fs::write(GUI_REQUEST, format!("{}\n", now)).map_err(|e| format!("{}: {}", GUI_REQUEST, e))?;
    println!("GUI {}{}", if now == "on" { "starting" } else { "stopping" }, if what == "on" { " (and at every boot)" } else if what == "off" { " (and not at boot)" } else { "" });
    Ok(0)
}

/// Started by init: keeps the GUI session running while it's wanted. The
/// session program (gui-session) owns the screen and input devices; it can be
/// Asta's compositor or any other compositor or window manager.
fn open_vt(path: &str) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).write(true).custom_flags(0o400).open(path).ok() // O_NOCTTY
}

/// The virtual terminal on the screen now, if there are any.
fn shown_vt() -> Option<u16> {
    asta_sys::vt_active(open_vt("/dev/tty0")?.as_fd()).ok()
}

/// After the GUI session ends (or crashes: a killed compositor can't clean
/// up), put its terminal back in text mode with the keyboard on, and show
/// the text terminal that was shown before.
fn restore_text_vt(text_vt: u16) {
    let Some(tty0) = open_vt("/dev/tty0") else { return };
    let Ok(now) = asta_sys::vt_active(tty0.as_fd()) else { return };
    // Only a terminal left in graphics mode: if the person is on another
    // text terminal, they stay there.
    let Some(gui) = open_vt(&format!("/dev/tty{}", now)) else { return };
    if now == text_vt || asta_sys::kd_mode(gui.as_fd()) != Ok(asta_sys::KD_GRAPHICS) {
        return;
    }
    let _ = asta_sys::kd_set_mode(gui.as_fd(), asta_sys::KD_TEXT);
    let _ = asta_sys::kd_set_keyboard(gui.as_fd(), asta_sys::K_UNICODE);
    let _ = asta_sys::vt_switch(tty0.as_fd(), text_vt);
}

fn gui_supervisor() -> Result<u8, String> {
    use std::process::{Child, Stdio};
    let mut child: Option<Child> = None;
    let mut started = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut quick_exits: u32 = 0;
    let (settings, _) = Settings::load();
    let mut wanted = settings.gui.unwrap_or(false);
    // The text terminal shown before the GUI took the screen.
    let mut text_vt: u16 = 1;
    let _ = fs::remove_file(GUI_REQUEST);
    loop {
        if let Ok(req) = fs::read_to_string(GUI_REQUEST) {
            let _ = fs::remove_file(GUI_REQUEST);
            wanted = req.trim() == "on";
            quick_exits = 0; // asked for again: the chosen session gets a new chance
        }
        // Reap a session that ended.
        if let Some(c) = child.as_mut() {
            if let Ok(Some(status)) = c.try_wait() {
                eprintln!("asta: GUI session exited ({})", status);
                child = None;
                restore_text_vt(text_vt);
                // Crashing straight away again and again: wait longer each time,
                // and after three in a row use Asta's own desktop instead
                // (until the GUI is next started by hand).
                let quick = started.elapsed() < Duration::from_secs(10);
                quick_exits = if quick { quick_exits.saturating_add(1) } else { 0 };
                backoff = if quick { backoff.saturating_mul(2).min(Duration::from_secs(60)) } else { Duration::from_secs(1) };
                std::thread::sleep(backoff);
            }
        }
        match (wanted, child.is_some()) {
            (true, false) => {
                let (s, _) = Settings::load();
                // The current generation's compositor, else the boot image's.
                let own = || -> String {
                    if fs::metadata("/current/bin/asta-compositor").is_ok() { "/current/bin/asta-compositor".into() } else { settings::DEFAULT_GUI_SESSION.into() }
                };
                let chosen = s.gui_session.unwrap_or_else(own);
                // A chosen session that keeps dying at once gives way to
                // Asta's own desktop; the setting stays as it is.
                let fell_back = quick_exits >= 3 && chosen != own();
                let program = if fell_back { own() } else { chosen.clone() };
                if fell_back {
                    eprintln!("asta: GUI session {} exited three times in a row; using Asta's own desktop", chosen);
                }
                let allowed = settings::check_program(&program).and_then(|()| settings::check_root_owned(&program));
                if let Err(e) = allowed {
                    let _ = fs::write(GUI_STATUS, format!("off: refusing gui-session {}: {}\n", program, e));
                    wanted = false;
                } else if !(0..8).any(|i| fs::metadata(format!("/dev/dri/card{}", i)).is_ok()) {
                    let _ = fs::write(GUI_STATUS, "off: no display device (/dev/dri/card*)\n");
                } else {
                    text_vt = shown_vt().filter(|n| *n > 0).unwrap_or(1);
                    match Command::new(&program).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).spawn() {
                        Ok(c) => {
                            let note = if fell_back { format!(" instead of {}, which kept exiting: fix it, then asta gui stop; asta gui start", chosen) } else { String::new() };
                            let _ = fs::write(GUI_STATUS, format!("on: {} (pid {}){}\n", program, c.id(), note));
                            child = Some(c);
                            started = Instant::now();
                        }
                        Err(e) => {
                            let _ = fs::write(GUI_STATUS, format!("off: can't start {}: {}\n", program, e));
                            wanted = false;
                        }
                    }
                }
            }
            (false, true) => {
                if let Some(mut c) = child.take() {
                    let pid = i32::try_from(c.id()).unwrap_or(0);
                    let _ = asta_sys::kill(pid, asta_sys::SIGTERM);
                    let asked = Instant::now();
                    while asked.elapsed() < Duration::from_secs(3) && matches!(c.try_wait(), Ok(None)) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let _ = c.kill();
                    let _ = c.wait();
                    restore_text_vt(text_vt);
                }
                let _ = fs::write(GUI_STATUS, "off\n");
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// ---------------------------------------------------------------- the installer (live ISO)

fn run_tool(program: &str, args: &[&str], input: Option<&str>) -> Result<String, String> {
    use std::process::Stdio;
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {}", program, e))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} {} failed: {}", program, args.join(" "), text.trim()))
    }
}

/// Install the live system onto an empty disk: the same layout as Asta's
/// qcow2 (boot, root, seed), the seed image written as is, and /persist
/// (the source, generations and settings; homes only with --keep-home).
fn install(disk: &str, flags: &[&str]) -> Result<u8, String> {
    let yes = flags.contains(&"--yes");
    let keep_home = flags.contains(&"--keep-home");
    if let Some(bad) = flags.iter().find(|f| !matches!(**f, "--yes" | "--keep-home")) {
        return Err(format!("unknown option {}", bad));
    }
    let name = disk.strip_prefix("/dev/").ok_or("give a whole disk, like /dev/vda")?;
    // Whole disks are in /sys/block; partitions aren't.
    let whole = fs::metadata(format!("/sys/block/{}", name)).is_ok();
    if !whole || !(name.starts_with("vd") || name.starts_with("sd") || name.starts_with("nvme") || name.starts_with("mmcblk")) || name.chars().any(|c| !c.is_ascii_alphanumeric()) {
        return Err(format!("{} doesn't look like a whole disk", disk));
    }
    if fs::metadata("/run/asta-live").is_err() {
        return Err("asta install runs from the live ISO".into());
    }
    let sectors: u64 = fs::read_to_string(format!("/sys/class/block/{}/size", name)).map_err(|e| format!("{}: {}", disk, e))?.trim().parse().map_err(|_bad| "can't read the disk size")?;
    let size_mib = sectors >> 11;
    let seed_bytes = fs::metadata("/run/live/cd/asta/seed.sfs").map_err(|e| format!("seed image: {}", e))?.len();
    let seed_mib = (seed_bytes >> 20).saturating_add(64);
    let boot_mib = 512;
    let needed = seed_mib.saturating_add(boot_mib).saturating_add(4096);
    if size_mib < needed {
        return Err(format!("{} is {} MiB; Asta needs at least {} MiB", disk, size_mib, needed));
    }
    // Only an empty disk: no partition table, no filesystem, not in use.
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    if mounts.lines().any(|l| l.starts_with(disk)) {
        return Err(format!("{} is in use", disk));
    }
    // blkid -p exits 2 when it finds nothing: only that counts as empty.
    let probe = Command::new("/usr/bin/blkid").args(["-p", disk]).output().map_err(|e| format!("blkid: {}", e))?;
    let existing = match probe.status.code() {
        Some(2) => String::new(),
        Some(0) => String::from_utf8_lossy(&probe.stdout).into_owned(),
        _ => return Err(format!("can't tell whether {} is empty: blkid failed ({})", disk, String::from_utf8_lossy(&probe.stderr).trim())),
    };
    let has_parts = fs::read_dir(format!("/sys/class/block/{}", name)).map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with(name))).unwrap_or(false);
    if !existing.trim().is_empty() || has_parts {
        return Err(format!("{} isn't empty ({}). Asta installs only onto an empty disk.", disk, existing.trim()));
    }
    let root_mib = size_mib.saturating_sub(boot_mib).saturating_sub(seed_mib).saturating_sub(2);
    println!("Install Asta onto {} ({} MiB):", disk, size_mib);
    println!("  1  boot  {:>6} MiB  FAT (the kernel)", boot_mib);
    println!("  2  seed  {:>6} MiB  the seed image, read-only", seed_mib);
    println!("  3  root  {:>6} MiB  ext4 (/persist: source, generations, settings{}); last, so it can grow", root_mib, if keep_home { ", homes" } else { "" });
    if !yes {
        println!("Nothing written. Run again with --yes to install.");
        return Ok(1);
    }
    let p = |n: u32| if name.starts_with("nvme") || name.starts_with("mmcblk") { format!("{}p{}", disk, n) } else { format!("{}{}", disk, n) };
    println!("== partitioning");
    let script = format!(
        "label: gpt\nsize={}MiB, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=asta-boot\nsize={}MiB, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=asta-seed\ntype=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=asta-root\n",
        boot_mib, seed_mib
    );
    run_tool("/usr/bin/sfdisk", &["-q", disk], Some(&script))?;
    std::thread::sleep(Duration::from_secs(1));
    println!("== boot partition");
    run_tool("/usr/bin/mkfs.vfat", &["-F", "32", "-n", "ASTA-BOOT", &p(1)], None)?;
    let boot = "/run/install/boot";
    fs::create_dir_all(boot).map_err(|e| e.to_string())?;
    asta_sys::mount(&p(1), boot, "vfat", 0, "").map_err(|e| format!("mount {}: {}", p(1), e))?;
    fs::create_dir_all(format!("{}/EFI/BOOT", boot)).map_err(|e| e.to_string())?;
    fs::create_dir_all(format!("{}/EFI/asta", boot)).map_err(|e| e.to_string())?;
    // AstaBoot starts first and boots the kernel with the generation chosen.
    fs::copy("/run/live/cd/asta/astaboot.efi", format!("{}/EFI/BOOT/BOOTX64.EFI", boot)).map_err(|e| format!("AstaBoot: {}", e))?;
    fs::copy("/run/live/cd/asta/BOOTX64.EFI", format!("{}/EFI/asta/linux.efi", boot)).map_err(|e| format!("kernel: {}", e))?;
    fs::write(format!("{}/EFI/asta/generations.txt", boot), "current\t1\n1\tconfirmed\tthe factory image\n").map_err(|e| format!("boot list: {}", e))?;
    println!("== seed ({} MiB)", seed_bytes >> 20);
    let mut src = File::open("/run/live/cd/asta/seed.sfs").map_err(|e| e.to_string())?;
    let mut dst = OpenOptions::new().write(true).open(p(2)).map_err(|e| format!("{}: {}", p(2), e))?;
    std::io::copy(&mut src, &mut dst).map_err(|e| format!("writing the seed: {}", e))?;
    dst.sync_all().map_err(|e| e.to_string())?;
    println!("== root partition");
    run_tool("/usr/bin/mkfs.ext4", &["-q", "-F", "-L", "asta-root", &p(3)], None)?;
    let root = "/run/install/root";
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    asta_sys::mount(&p(3), root, "ext4", 0, "").map_err(|e| format!("mount {}: {}", p(3), e))?;
    let mut items = vec!["src", "store", "generations", "current", "release", "asta", "var", "README"];
    if keep_home {
        items.extend(["root", "home"]);
    }
    for item in items {
        let from = format!("/persist/{}", item);
        if fs::symlink_metadata(&from).is_ok() {
            run_tool("/usr/bin/cp", &["-a", &from, &format!("{}/", root)], None)?;
        }
    }
    if !keep_home {
        // A fresh start: the first boot asks its questions again.
        let _ = fs::remove_file(format!("{}/asta/settings", root));
    }
    asta_sys::sync();
    for m in [root, boot] {
        let _ = run_tool("/usr/bin/umount", &[m], None);
    }
    asta_sys::sync();
    println!("Installed. Power off (menu: p), remove the ISO, and boot from the disk.");
    Ok(0)
}

/// AstaBoot started the boot image from before the last upgrade, because the
/// newer one didn't come up three times: say so on every console, with the
/// way back.
fn previous_image_warning() -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").ok()?;
    cmdline.split_whitespace().any(|w| w == "asta.previous-image=1").then(|| {
        "\nThis is the boot image from before the last upgrade: the newer one didn't come up\n\
         in its last three tries. To try the newer one again, run: asta boot retry\n\
         (then restart), or press r at the boot menu. If it keeps failing, boot the\n\
         Asta ISO and run: asta repair DISK\n"
            .to_string()
    })
}

/// Restart or power off the machine: ask init (its control pipe), which
/// stops every process, syncs the disks and then does it. Asked from here
/// directly, this process would die with its terminal before finishing.
fn power(what: &str) -> Result<u8, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    const CONTROL: &str = "/run/asta/init.ctl";
    const O_NONBLOCK: i32 = 0o4000;
    let mut ctl = fs::OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open(CONTROL).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied => "only root can restart or power off the machine".to_string(),
        _ => format!("{}: {}", CONTROL, e),
    })?;
    println!("{}", if what == "restart" { "Restarting..." } else { "Powering off..." });
    let _ = std::io::stdout().flush();
    ctl.write_all(format!("{}\n", what).as_bytes()).map_err(|e| format!("{}: {}", CONTROL, e))?;
    // init stops everything within a few seconds, this included.
    std::thread::sleep(Duration::from_secs(60));
    Err("init didn't act on the request (see the kernel log)".into())
}

/// Give the newer boot image its three tries back (EFI/asta/boot.txt): the
/// next restart starts it again.
fn boot_retry() -> Result<u8, String> {
    const TRIES: &str = "/boot/EFI/asta/boot.txt";
    if fs::metadata("/boot/EFI/asta").is_err() {
        return Err("there's no boot partition on /boot (the live system has none)".into());
    }
    fs::write(TRIES, "asta-boot 1 tries 3\n").map_err(|e| format!("{}: {}", TRIES, e))?;
    asta_sys::sync();
    println!("The newer boot image gets three more tries, from the next restart.");
    Ok(0)
}

// ---------------------------------------------------------------- run-tty (for terminal apps)

/// Run `program` as the leader of a new session on terminal `tty` (a pty's
/// slave side), with the given size. Used by asta-term for its shell.
fn run_tty(tty: &str, cols: &str, rows: &str, program: &str, args: &[&str]) -> Result<u8, String> {
    if !tty.starts_with("/dev/pts/") {
        return Err("run-tty only runs on /dev/pts terminals".into());
    }
    let (cols, rows): (u16, u16) = (cols.parse().map_err(|_bad| "bad column count")?, rows.parse().map_err(|_bad| "bad row count")?);
    asta_sys::setsid().map_err(|e| format!("setsid: {}", e))?;
    let term = OpenOptions::new().read(true).write(true).open(tty).map_err(|e| format!("{}: {}", tty, e))?;
    asta_sys::set_controlling_tty(term.as_fd()).map_err(|e| format!("{}: {}", tty, e))?;
    asta_sys::set_window_size(term.as_fd(), WinSize { rows, cols, xpixel: 0, ypixel: 0 }).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(program);
    cmd.args(args);
    attach(&mut cmd, &term)?;
    Err(format!("{}: {}", program, cmd.exec()))
}

// ---------------------------------------------------------------- terminal size

/// A virtio console can't report its size, so ask the terminal itself: move
/// the cursor far to the bottom right, ask where it ended up, then put it back.
fn query_size(tty: &mut File) -> Result<WinSize, String> {
    let saved = asta_sys::termios(tty.as_fd()).map_err(|e| format!("not a terminal: {}", e))?;
    let mut raw = saved;
    raw.lflag &= !(asta_sys::ICANON | asta_sys::ECHO);
    if let Some(c) = raw.cc.get_mut(asta_sys::VMIN) {
        *c = 0;
    }
    if let Some(c) = raw.cc.get_mut(asta_sys::VTIME) {
        *c = 2; // each read waits at most 0.2 s
    }
    asta_sys::set_termios(tty.as_fd(), &raw).map_err(|e| e.to_string())?;
    let answer = ask_terminal(tty);
    // Always restore the terminal, whatever the answer was.
    let restored = asta_sys::set_termios(tty.as_fd(), &saved);
    let answer = answer?;
    restored.map_err(|e| e.to_string())?;
    parse_cursor_report(&answer).ok_or_else(|| "the terminal didn't report its size".to_string())
}

fn ask_terminal(tty: &mut File) -> Result<Vec<u8>, String> {
    // Save cursor, go to row/column 999 (clamped to the edge), report, restore.
    tty.write_all(b"\x1b7\x1b[999;999H\x1b[6n\x1b8").map_err(|e| e.to_string())?;
    let mut answer = Vec::new();
    let start = Instant::now();
    let mut buf = [0u8; 64];
    while start.elapsed() < Duration::from_secs(2) && answer.len() < 64 && !answer.contains(&b'R') {
        let n = tty.read(&mut buf).map_err(|e| e.to_string())?;
        answer.extend(buf.iter().take(n));
    }
    Ok(answer)
}

/// Parse a cursor position report, ESC [ rows ; cols R.
fn parse_cursor_report(answer: &[u8]) -> Option<WinSize> {
    let text = std::str::from_utf8(answer).ok()?;
    let start = text.rfind("\x1b[")?;
    let report = text.get(start.checked_add(2)?..)?;
    let (rows, rest) = report.split_once(';')?;
    let (cols, _) = rest.split_once('R')?;
    let rows: u16 = rows.parse().ok()?;
    let cols: u16 = cols.parse().ok()?;
    if !(4..=1000).contains(&rows) || !(10..=1000).contains(&cols) {
        return None;
    }
    Some(WinSize { rows, cols, xpixel: 0, ypixel: 0 })
}

fn resize(tty: &mut File) -> Result<WinSize, String> {
    let ws = query_size(tty)?;
    asta_sys::set_window_size(tty.as_fd(), ws).map_err(|e| e.to_string())?;
    Ok(ws)
}

fn resize_stdin() -> Result<u8, String> {
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty").map_err(|e| format!("/dev/tty: {}", e))?;
    let ws = resize(&mut tty)?;
    println!("{} rows, {} columns", ws.rows, ws.cols);
    Ok(0)
}

// ---------------------------------------------------------------- the console session

/// Read one line from the terminal (canonical mode), trimmed. Gives up after
/// `timeout` if one is given; None then, or on end of input.
fn read_line(tty: &mut File, timeout: Option<Duration>) -> Result<Option<String>, String> {
    let saved = asta_sys::termios(tty.as_fd()).map_err(|e| e.to_string())?;
    let mut t: Termios = saved;
    t.lflag |= asta_sys::ICANON | asta_sys::ECHO;
    t.iflag |= asta_sys::ICRNL;
    asta_sys::set_termios(tty.as_fd(), &t).map_err(|e| e.to_string())?;
    let result = match timeout {
        None => read_canonical(tty),
        Some(limit) => read_with_timeout(tty, limit),
    };
    asta_sys::set_termios(tty.as_fd(), &saved).map_err(|e| e.to_string())?;
    result
}

fn read_canonical(tty: &mut File) -> Result<Option<String>, String> {
    let mut buf = [0u8; 256];
    let n = tty.read(&mut buf).map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).trim().to_string()))
}

/// Wait up to `limit` for a keypress (raw mode, one key), for "press Enter for
/// the menu" style prompts.
fn read_with_timeout(tty: &mut File, limit: Duration) -> Result<Option<String>, String> {
    let saved = asta_sys::termios(tty.as_fd()).map_err(|e| e.to_string())?;
    let mut raw = saved;
    raw.lflag &= !(asta_sys::ICANON | asta_sys::ECHO);
    if let Some(c) = raw.cc.get_mut(asta_sys::VMIN) {
        *c = 0;
    }
    if let Some(c) = raw.cc.get_mut(asta_sys::VTIME) {
        *c = 1;
    }
    asta_sys::set_termios(tty.as_fd(), &raw).map_err(|e| e.to_string())?;
    let start = Instant::now();
    let mut buf = [0u8; 16];
    let mut got = None;
    while start.elapsed() < limit {
        let n = tty.read(&mut buf).map_err(|e| e.to_string());
        match n {
            Ok(0) => continue,
            Ok(n) => {
                got = Some(String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).trim().to_string());
                break;
            }
            Err(e) => {
                asta_sys::set_termios(tty.as_fd(), &saved).map_err(|e2| e2.to_string())?;
                return Err(e);
            }
        }
    }
    asta_sys::set_termios(tty.as_fd(), &saved).map_err(|e| e.to_string())?;
    Ok(got)
}

fn say(tty: &mut File, text: &str) -> Result<(), String> {
    // CRLF only where the terminal doesn't add the CR itself.
    let text = asta_sys::terminal_text(tty.as_fd(), text);
    tty.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

fn ask_agent(tty: &mut File) -> Result<String, String> {
    let list = agents::registry().unwrap_or_default();
    say(tty, "\nWhich coding agent should run here? It's downloaded now (none is built in).\n")?;
    for (i, a) in list.iter().enumerate() {
        say(tty, &format!("  {}  {}\n", i.saturating_add(1), a.title))?;
    }
    say(tty, &format!("  {}  none: just a shell\n", list.len().saturating_add(1)))?;
    say(tty, "(Change it later with: asta agent use NAME)\n")?;
    loop {
        say(tty, "Coding agent [1]: ")?;
        let answer = match read_line(tty, None)? {
            None => return Err("the console closed".into()),
            Some(a) => a,
        };
        let n: usize = if answer.is_empty() { 1 } else { answer.parse().unwrap_or(0) };
        if let Some(a) = n.checked_sub(1).and_then(|i| list.get(i)) {
            return Ok(a.name.clone());
        }
        if n == list.len().saturating_add(1) {
            return Ok("shell".into());
        }
        say(tty, "Please answer with one of the numbers.\n")?;
    }
}

fn ask_root(tty: &mut File) -> Result<bool, String> {
    say(tty, "\nShould the coding agent run as root? It's a VM, so yes is suggested.\n")?;
    say(tty, "(Change it later with: asta set claude-root yes|no)\n")?;
    loop {
        say(tty, "Run it as root? [Y/n] ")?;
        match read_line(tty, None)?.as_deref() {
            None => return Err("the console closed".into()),
            Some("") => return Ok(true),
            Some(answer) => match settings::parse_bool(&answer.to_ascii_lowercase()) {
                Ok(b) => return Ok(b),
                Err(_) => say(tty, "Please answer y or n.\n")?,
            },
        }
    }
}

fn ask_timezone(tty: &mut File) -> Result<String, String> {
    loop {
        say(tty, "Time zone, e.g. Australia/Sydney or Europe/London [UTC]: ")?;
        let answer = match read_line(tty, None)? {
            None => return Err("the console closed".into()),
            Some(a) if a.is_empty() => "UTC".to_string(),
            Some(a) => a,
        };
        match settings::check_timezone(&answer) {
            Ok(()) => return Ok(answer),
            Err(e) => say(tty, &format!("{}\n", e))?,
        }
    }
}

/// Make sure the unprivileged user's home exists and is theirs.
fn prepare_claude_home() -> Result<(), String> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(CLAUDE_HOME).map_err(|e| format!("{}: {}", CLAUDE_HOME, e))?;
    chown(CLAUDE_HOME, Some(CLAUDE_UID), Some(CLAUDE_GID)).map_err(|e| format!("{}: {}", CLAUDE_HOME, e))?;
    fs::set_permissions(CLAUDE_HOME, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {}", CLAUDE_HOME, e))
}

fn is_vt(tty_path: &str) -> bool {
    tty_path.strip_prefix("/dev/tty").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Hold the setup lock while `f` runs (another console may be asking the
/// first-boot questions or downloading the agent already).
fn with_setup_lock<T>(tty: &mut File, f: impl FnOnce(&mut File) -> Result<T, String>) -> Result<T, String> {
    fs::DirBuilder::new().recursive(true).mode(0o755).create("/run/asta").map_err(|e| e.to_string())?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(SETUP_LOCK).map_err(|e| format!("{}: {}", SETUP_LOCK, e))?;
    if asta_sys::flock(lock.as_fd(), true, false).is_err() {
        say(tty, "(Another console is setting up; waiting for it.)\n")?;
        asta_sys::flock(lock.as_fd(), true, true).map_err(|e| format!("{}: {}", SETUP_LOCK, e))?;
    }
    let r = f(tty);
    drop(lock);
    r
}

fn console(tty_path: &str, wait: bool) -> Result<u8, String> {
    // Our own session, with the console as its controlling terminal, so
    // whatever we exec gets job control and Ctrl-C.
    asta_sys::setsid().map_err(|e| format!("setsid: {}", e))?;
    let mut tty = OpenOptions::new().read(true).write(true).open(tty_path).map_err(|e| format!("{}: {}", tty_path, e))?;
    asta_sys::set_controlling_tty(tty.as_fd()).map_err(|e| format!("{}: can't become the controlling terminal: {}", tty_path, e))?;
    let vt = is_vt(tty_path);
    let _ = TERM.set(if vt && fs::metadata("/usr/share/terminfo/l/linux").is_ok() { "linux" } else { "xterm-256color" });

    // init's pause before a restart is ours to take (init never sleeps).
    let pause: u64 = std::env::var("ASTA_CONSOLE_PAUSE").ok().and_then(|v| v.parse().ok()).unwrap_or(0).min(60);
    std::thread::sleep(Duration::from_secs(pause));

    // A screen terminal starts clean, as getty leaves it (the boot messages
    // are in the kernel log, /dev/kmsg).
    if vt && std::env::var("ASTA_CONSOLE_PREVIOUS").is_err() {
        say(&mut tty, "\x1b[H\x1b[2J")?;
    }
    if wait {
        // Like a getty: nothing runs on this line until someone is here.
        let name = tty_path.strip_prefix("/dev/").unwrap_or(tty_path);
        say(&mut tty, &format!("\nAsta ({}). Press Enter to start the coding agent here.\n", name))?;
        if read_line(&mut tty, None)?.is_none() {
            return Err("the console closed".into());
        }
    }

    // A screen terminal knows its size; ask anything else (a serial line's
    // far end), and assume the classic size if it doesn't answer.
    let known = asta_sys::window_size(tty.as_fd()).map(|w| w.rows > 0 && w.cols > 0).unwrap_or(false);
    if !(vt && known) && resize(&mut tty).is_err() {
        let ws = WinSize { rows: 24, cols: 80, xpixel: 0, ypixel: 0 };
        asta_sys::set_window_size(tty.as_fd(), ws).map_err(|e| e.to_string())?;
    }

    let failures: u32 = std::env::var("ASTA_CONSOLE_FAILURES").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let previous = std::env::var("ASTA_CONSOLE_PREVIOUS").ok();

    if previous.is_none() && !wait {
        say(&mut tty, "\nAsta. Your coding agent runs here; other terminals (Alt+F1..F6 on the screen, serial lines) can start one too.\n")?;
    }
    if vt && previous.is_none() {
        say(&mut tty, SCREEN_HINT)?;
    }
    if previous.is_none() {
        if let Some(hint) = live_hint() {
            say(&mut tty, &hint)?;
        }
        if let Some(warning) = previous_image_warning() {
            say(&mut tty, &warning)?;
        }
        // What the last upgrade did (once: the first session after it says it).
        if let Some(result) = upgrade::take_result() {
            say(&mut tty, &format!("\n{}", result))?;
        }
    }
    // The first question is asked before taking the setup lock, so whichever
    // terminal someone actually answers on does the setup (the screen may
    // have nobody in front of it); a terminal answered later finds the
    // settings saved and skips the rest.
    let early_agent = if Settings::load().0.agent.is_none() { Some(ask_agent(&mut tty)?) } else { None };
    let s = with_setup_lock(&mut tty, |tty| {
        // Read the settings under the lock: another console may have just saved them.
        let (mut s, warnings) = Settings::load();
        for w in &warnings {
            say(tty, &format!("asta: {}\n", w))?;
        }
        let mut changed = false;
        if s.agent.is_none() {
            s.agent = Some(match early_agent {
                Some(a) => a,
                None => ask_agent(tty)?,
            });
            changed = true;
        }
        if s.claude_root.is_none() {
            s.claude_root = Some(ask_root(tty)?);
            changed = true;
        }
        if s.timezone.is_none() {
            s.timezone = Some(ask_timezone(tty)?);
            changed = true;
        }
        if changed {
            s.save()?;
            settings::apply_timezone(s.timezone.as_deref())?;
            say(tty, "Saved.\n")?;
        }
        Ok(s)
    })?;
    let agent = s.agent.clone().unwrap_or_else(|| "shell".into());
    let title = agents::find(&agent).map(|a| a.title).unwrap_or_else(|_| agent.clone());

    // After the agent exits: a moment to pick something else.
    if let Some(prev) = &previous {
        if failures >= MAX_QUICK_FAILURES {
            say(&mut tty, &format!("\n{} failed to start {} times in a row ({}).\n", title, failures, prev))?;
            say(&mut tty, "Starting a root shell instead (or press m at the next restart for the menu).\nType exit to try again.\n")?;
            return exec_shell(tty);
        }
        say(&mut tty, &format!("\n{} exited ({}). Restarting in 5 s; press m for the menu.\n", title, prev))?;
        if let Some(key) = read_line(&mut tty, Some(Duration::from_secs(5)))? {
            if key.eq_ignore_ascii_case("m") {
                return menu(tty);
            }
        }
    }
    run_agent(tty, &agent, s.claude_root.unwrap_or(false))
}

/// Start the chosen agent (installing it first if it isn't yet), or a shell.
fn run_agent(mut tty: File, name: &str, as_root: bool) -> Result<u8, String> {
    if name == "shell" {
        return exec_shell(tty);
    }
    let a = match agents::find(name) {
        Ok(a) => a,
        Err(e) => {
            say(&mut tty, &format!("\n{}\n", e))?;
            return menu(tty);
        }
    };
    // Under the setup lock, and checked again there: another console may
    // be downloading the same agent.
    let installed = with_setup_lock(&mut tty, |tty| if a.installed() { Ok(Ok(())) } else { Ok(agents::install(&a, tty)) })?;
    {
        if let Err(e) = installed {
            say(&mut tty, &format!("\nCouldn't install {}: {}\n(Is the network up? Try again from the menu.)\n", a.title, e))?;
            return menu(tty);
        }
    }
    exec_agent(tty, &a, as_root)
}

fn menu(mut tty: File) -> Result<u8, String> {
    loop {
        let (s, _) = Settings::load();
        let agent = s.agent.clone().unwrap_or_else(|| "shell".into());
        let title = agents::find(&agent).map(|a| a.title).unwrap_or_else(|_| "a root shell".into());
        say(&mut tty, &format!("\n  c  {}\n  g  choose another coding agent\n  a  rescue agent (works when the coding agent doesn't)\n  s  root shell (bash)\n  r  reboot\n  p  power off\nChoice [c]: ", title))?;
        match read_line(&mut tty, None)?.as_deref() {
            None => return Err("the console closed".into()),
            Some("") | Some("c") => return run_agent(tty, &agent, s.claude_root.unwrap_or(false)),
            Some("g") => {
                let chosen = ask_agent(&mut tty)?;
                let (mut s, _) = Settings::load();
                s.set("agent", &chosen)?;
                s.save()?;
                return run_agent(tty, &chosen, s.claude_root.unwrap_or(false));
            }
            Some("s") => return exec_shell(tty),
            Some("a") => return exec_rescue(tty),
            Some("r") => return Ok(EXIT_REBOOT),
            Some("p") => return Ok(EXIT_POWER_OFF),
            Some(_) => {}
        }
    }
}

/// The environment every console program gets: from init's /run/asta/env.
fn session_env(cmd: &mut Command, home: &str, user: &str) {
    cmd.env_clear()
        .env("PATH", "/current/bin:/persist/agents/bin:/usr/bin:/asta")
        .env("HOME", home)
        .env("USER", user)
        .env("LOGNAME", user)
        .env("SHELL", "/usr/bin/bash")
        .env("TERM", TERM.get().copied().unwrap_or("xterm-256color"))
        .env("LANG", "C.UTF-8");
    if let Ok(proxy) = std::env::var("ASTA_EGRESS") {
        let url = format!("http://{}", proxy);
        cmd.env("HTTPS_PROXY", &url).env("HTTP_PROXY", &url).env("https_proxy", &url).env("http_proxy", &url);
        cmd.env("NO_PROXY", "10.0.2.100,localhost,127.0.0.1").env("no_proxy", "10.0.2.100,localhost,127.0.0.1");
    }
}

fn attach(cmd: &mut Command, tty: &File) -> Result<(), String> {
    let clone = |f: &File| f.try_clone().map_err(|e| e.to_string());
    cmd.stdin(clone(tty)?).stdout(clone(tty)?).stderr(clone(tty)?);
    Ok(())
}

/// Asta's guide for agents that read AGENTS.md (Codex, opencode, Crush...)
/// in the directory they start in; Claude Code reads /etc/claude-code instead.
fn link_agents_md(home: &str) {
    let link = format!("{}/AGENTS.md", home);
    if fs::symlink_metadata(&link).is_err() {
        let _ = std::os::unix::fs::symlink("/etc/asta/AGENTS.md", &link);
    }
}

fn exec_agent(mut tty: File, a: &agents::Agent, as_root: bool) -> Result<u8, String> {
    let mut cmd = Command::new(a.path());
    attach(&mut cmd, &tty)?;
    if as_root {
        link_agents_md("/root");
        session_env(&mut cmd, "/root", "root");
        cmd.current_dir("/root");
    } else {
        prepare_claude_home()?;
        link_agents_md(CLAUDE_HOME);
        let _ = std::os::unix::fs::lchown(format!("{}/AGENTS.md", CLAUDE_HOME), Some(CLAUDE_UID), Some(CLAUDE_GID));
        session_env(&mut cmd, CLAUDE_HOME, "claude");
        cmd.current_dir(CLAUDE_HOME);
        // Fail closed: if the switch to the claude user doesn't fully happen,
        // stop here. The agent never starts as root by accident.
        if let Err(e) = asta_sys::drop_privileges(CLAUDE_UID, CLAUDE_GID) {
            say(&mut tty, &format!("\nCouldn't switch to the claude user ({}); not starting {}.\n", e, a.title))?;
            return Err(format!("dropping privileges failed: {}", e));
        }
    }
    let err = cmd.exec();
    say(&mut tty, &format!("\nCouldn't start {}: {}\n", a.title, err))?;
    Ok(127)
}

fn exec_rescue(tty: File) -> Result<u8, String> {
    let mut cmd = Command::new("/asta/agent");
    cmd.arg("--rescue");
    attach(&mut cmd, &tty)?;
    session_env(&mut cmd, "/root", "root");
    cmd.env("ASTA_MODE", "rescue").current_dir("/root");
    Err(format!("couldn't start the rescue agent: {}", cmd.exec()))
}

fn exec_shell(tty: File) -> Result<u8, String> {
    let mut cmd = Command::new("/usr/bin/bash");
    cmd.arg("-l");
    attach(&mut cmd, &tty)?;
    session_env(&mut cmd, "/root", "root");
    cmd.current_dir("/root");
    Err(format!("couldn't start bash: {}", cmd.exec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_reports_parse() {
        assert_eq!(parse_cursor_report(b"\x1b[40;120R"), Some(WinSize { rows: 40, cols: 120, xpixel: 0, ypixel: 0 }));
        // Typed-ahead keys before the report don't confuse it.
        assert_eq!(parse_cursor_report(b"abc\x1b[50;200R").map(|w| (w.rows, w.cols)), Some((50, 200)));
        for bad in [&b""[..], b"\x1b[R", b"\x1b[0;0R", b"\x1b[99999;1R", b"\x1b[a;bR", b"garbage"] {
            assert_eq!(parse_cursor_report(bad), None, "{:?}", bad);
        }
    }
}
