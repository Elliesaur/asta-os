//! `asta repair DISK`: from the live ISO, put an installed Asta that won't
//! start back on its feet without touching what's on /persist.
//!
//! It works down the things a boot needs, and fixes only what's broken:
//!
//! 1. the partition table: rewritten from whichever copy still reads (GPT
//!    keeps two), so both are whole again;
//! 2. the boot partition: checked, or made again if it can't be mounted;
//!    AstaBoot is always put back from the ISO; the boot image is kept when
//!    it looks like one and hasn't used up its tries (it loads but never
//!    comes up), else the one from before the last upgrade takes its place,
//!    else the ISO's;
//! 3. the seed partition: written again from the ISO's seed when it has no
//!    usable seed;
//! 4. the root partition: e2fsck, which repairs in place. It is never
//!    formatted: if e2fsck can't fix it, repair says so and stops there.
//!
//! Without `--yes` it only looks, and says what it would do.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::process::{Command, Stdio};

type R<T> = Result<T, String>;

const LIVE: &str = "/run/live/cd/asta";
const BOOT_AT: &str = "/run/repair/boot";
const SEED_AT: &str = "/run/repair/seed";
const UPGRADE_LEN: u64 = 45;

struct Parts {
    boot: String,
    seed: String,
    root: String,
}

pub fn run(disk: &str, flags: &[&str]) -> R<u8> {
    let yes = flags.contains(&"--yes");
    if let Some(bad) = flags.iter().find(|f| **f != "--yes") {
        return Err(format!("unknown option {}", bad));
    }
    let name = disk.strip_prefix("/dev/").ok_or("give a whole disk, like /dev/vda")?;
    if fs::metadata(format!("/sys/block/{}", name)).is_err() || name.chars().any(|c| !c.is_ascii_alphanumeric()) {
        return Err(format!("{} doesn't look like a whole disk", disk));
    }
    if fs::metadata("/run/asta-live").is_err() {
        return Err("asta repair runs from the live ISO".into());
    }
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    if mounts.lines().any(|l| l.starts_with(disk)) {
        return Err(format!("{} is in use", disk));
    }
    let mut done: Vec<String> = Vec::new();
    let mut todo: Vec<String> = Vec::new();

    // 1. The partition table.
    let dump = table(disk)?;
    let parts = find_parts(&dump).ok_or_else(|| format!("{} has no Asta partitions (asta-boot, asta-seed, asta-root) in a partition table that still reads; repair can't guess where they were", disk))?;
    if !table_is_whole(disk) {
        if yes {
            super::run_tool("/usr/bin/sfdisk", &["-q", "--force", disk], Some(&dump))?;
            let _ = super::run_tool("/usr/bin/sfdisk", &["-q", "--relocate", "gpt-bak-std", disk], None);
            std::thread::sleep(std::time::Duration::from_secs(1));
            done.push("wrote the partition table again (both copies)".into());
        } else {
            todo.push("write the partition table again (one copy is damaged)".into());
        }
    }

    // 2. The boot partition.
    fs::create_dir_all(BOOT_AT).map_err(|e| e.to_string())?;
    let boot_mounts = asta_sys::mount(&parts.boot, BOOT_AT, "vfat", 0, "").is_ok();
    if !boot_mounts {
        if yes {
            super::run_tool("/usr/bin/mkfs.vfat", &["-F", "32", "-n", "ASTA-BOOT", &parts.boot], None)?;
            asta_sys::mount(&parts.boot, BOOT_AT, "vfat", 0, "").map_err(|e| format!("mount {}: {}", parts.boot, e))?;
            done.push("made the boot partition again (it couldn't be mounted)".into());
        } else {
            todo.push("make the boot partition again (it can't be mounted)".into());
        }
    }
    if boot_mounts || yes {
        let result = boot_files(yes, &mut done, &mut todo);
        let _ = asta_sys::umount(BOOT_AT);
        result?;
    }

    // 3. The seed partition.
    if !seed_usable(&parts.seed) {
        let image = format!("{}/seed.sfs", LIVE);
        let need = fs::metadata(&image).map_err(|e| format!("the ISO's seed: {}", e))?.len();
        let have = sectors(&parts.seed)?.saturating_mul(512);
        if need > have {
            return Err(format!("the seed partition {} has no usable seed, and the ISO's seed ({} MiB) doesn't fit in it ({} MiB)", parts.seed, need >> 20, have >> 20));
        }
        if yes {
            let mut src = File::open(&image).map_err(|e| e.to_string())?;
            let mut dst = OpenOptions::new().write(true).open(&parts.seed).map_err(|e| format!("{}: {}", parts.seed, e))?;
            std::io::copy(&mut src, &mut dst).map_err(|e| format!("writing the seed: {}", e))?;
            dst.sync_all().map_err(|e| e.to_string())?;
            done.push("wrote the ISO's seed onto the seed partition".into());
        } else {
            todo.push("write the ISO's seed onto the seed partition (it has no usable seed)".into());
        }
    }

    // 4. The root partition: checked and repaired in place, never formatted.
    // With a damaged first superblock and a journal to replay, e2fsck's first
    // pass replays it and stops; the next pass finishes the repair.
    let fsck = || Command::new("/usr/bin/e2fsck").args([if yes { "-y" } else { "-n" }, &parts.root]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().map_err(|e| format!("e2fsck: {}", e));
    let mut check = fsck()?;
    let mut repaired = false;
    for _ in 0..2 {
        if yes && check.code().is_some_and(|c| c >= 4) {
            repaired = true;
            check = fsck()?;
        }
    }
    match (check.code(), yes) {
        (Some(0), true) if repaired => done.push("repaired the root filesystem (/persist)".into()),
        (Some(0), _) => {}
        (Some(1 | 2), true) => done.push("repaired the root filesystem (/persist)".into()),
        (_, false) => todo.push("check and repair the root filesystem (/persist)".into()),
        (code, true) => {
            report(&done, "Done so far");
            return Err(format!("e2fsck couldn't repair the root filesystem on {} ({:?}). Nothing on it was erased; copy what you need from it before trying anything else.", parts.root, code));
        }
    }
    asta_sys::sync();

    if yes {
        if done.is_empty() {
            println!("Nothing needed repairing on {}.", disk);
        } else {
            report(&done, &format!("Repaired {}", disk));
            println!("Power off, remove the ISO, and boot from the disk.");
        }
        Ok(0)
    } else if todo.is_empty() {
        println!("Nothing needs repairing on {}.", disk);
        Ok(0)
    } else {
        report(&todo, &format!("{} needs repairs. asta repair {} --yes would", disk, disk));
        Ok(1)
    }
}

fn report(lines: &[String], title: &str) {
    println!("{}:", title);
    for l in lines {
        println!("  - {}", l);
    }
}

/// The disk's partition table as `sfdisk -d` prints it (from whichever GPT
/// copy reads).
fn table(disk: &str) -> R<String> {
    let out = Command::new("/usr/bin/sfdisk").args(["-d", disk]).stdin(Stdio::null()).output().map_err(|e| format!("sfdisk: {}", e))?;
    if !out.status.success() {
        return Err(format!("{}'s partition table can't be read: {}", disk, String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Both GPT copies agree and check out (`sfdisk --verify` is quiet about a
/// healthy table).
fn table_is_whole(disk: &str) -> bool {
    Command::new("/usr/bin/sfdisk").args(["--verify", disk]).stdin(Stdio::null()).output().is_ok_and(|o| {
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)).to_lowercase();
        o.status.success() && !text.contains("corrupt") && !text.contains("backup") && !text.contains("mismatch")
    })
}

/// The device of each Asta partition, by its GPT name in an sfdisk dump
/// (`/dev/vda1 : start=..., name="asta-boot"`).
fn find_parts(dump: &str) -> Option<Parts> {
    let dev = |name: &str| dump.lines().find(|l| l.contains(&format!("name=\"{}\"", name))).and_then(|l| l.split_whitespace().next()).map(String::from);
    Some(Parts { boot: dev("asta-boot")?, seed: dev("asta-seed")?, root: dev("asta-root")? })
}

fn sectors(part: &str) -> R<u64> {
    let name = part.strip_prefix("/dev/").ok_or("not a device")?;
    fs::read_to_string(format!("/sys/class/block/{}/size", name)).map_err(|e| format!("{}: {}", part, e))?.trim().parse().map_err(|_bad| format!("{}: can't read its size", part))
}

/// A UEFI program starts with "MZ"; a boot image is megabytes of it.
fn looks_like_image(path: &str, at_least: u64) -> bool {
    let mut head = [0u8; 2];
    File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"MZ" && fs::metadata(path).is_ok_and(|m| m.len() >= at_least)
}

/// AstaBoot and the boot image, on the mounted boot partition.
fn boot_files(yes: bool, done: &mut Vec<String>, todo: &mut Vec<String>) -> R<()> {
    let astaboot = format!("{}/EFI/BOOT/BOOTX64.EFI", BOOT_AT);
    let kernel = format!("{}/EFI/asta/linux.efi", BOOT_AT);
    let previous = format!("{}/EFI/asta/linux.prev.efi", BOOT_AT);
    let upgrade = format!("{}/EFI/asta/upgrade.txt", BOOT_AT);
    let ours = fs::read(format!("{}/astaboot.efi", LIVE)).map_err(|e| format!("the ISO's AstaBoot: {}", e))?;
    if fs::read(&astaboot).ok().as_deref() != Some(&ours[..]) {
        if yes {
            fs::create_dir_all(format!("{}/EFI/BOOT", BOOT_AT)).map_err(|e| e.to_string())?;
            fs::write(&astaboot, &ours).map_err(|e| format!("AstaBoot: {}", e))?;
            done.push("put AstaBoot back from the ISO".into());
        } else {
            todo.push("put AstaBoot back from the ISO (it's missing or different)".into());
        }
    }
    // An image that loads but never comes up used all its tries (boot.txt).
    let tries = format!("{}/EFI/asta/boot.txt", BOOT_AT);
    let never_up = fs::read_to_string(&tries).is_ok_and(|t| t == "asta-boot 1 tries 0\n");
    if never_up || !looks_like_image(&kernel, 1 << 20) {
        let from_previous = looks_like_image(&previous, 1 << 20);
        let what = if from_previous { "the boot image from before the last upgrade" } else { "the ISO's boot image" };
        if yes {
            fs::create_dir_all(format!("{}/EFI/asta", BOOT_AT)).map_err(|e| e.to_string())?;
            let source = if from_previous { previous.clone() } else { format!("{}/BOOTX64.EFI", LIVE) };
            fs::copy(&source, &kernel).map_err(|e| format!("the boot image: {}", e))?;
            let _ = fs::remove_file(&tries);
            done.push(format!("replaced the boot image with {}", what));
        } else {
            todo.push(format!("replace the boot image with {} (it's missing, isn't one, or never comes up)", what));
        }
    }
    // A staged upgrade's note that no longer reads would only confuse; the
    // upgrade itself is undone by the next boot.
    if fs::metadata(&upgrade).is_ok_and(|m| m.len() != UPGRADE_LEN) {
        if yes {
            fs::remove_file(&upgrade).map_err(|e| format!("{}: {}", upgrade, e))?;
            done.push("removed a damaged upgrade note".into());
        } else {
            todo.push("remove a damaged upgrade note".into());
        }
    }
    Ok(())
}

/// A seed partition init can use: it mounts (ext4 from the host's images,
/// squashfs from an install) and has a shell.
fn seed_usable(part: &str) -> bool {
    if fs::create_dir_all(SEED_AT).is_err() {
        return false;
    }
    let mounted = ["ext4", "squashfs"].iter().any(|t| asta_sys::mount(part, SEED_AT, t, asta_sys::MS_RDONLY, "").is_ok());
    let ok = mounted && fs::metadata(format!("{}/bin/bash", SEED_AT)).is_ok();
    if mounted {
        let _ = asta_sys::umount(SEED_AT);
    }
    ok
}
