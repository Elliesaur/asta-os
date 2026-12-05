//! `asta disk grow`: let the root partition (/persist) fill its disk.
//!
//! The root partition is last on Asta's disks (boot, seed, root), so when the
//! disk is bigger than the partitions (a 40 GiB virtual disk built with a
//! 4 GiB root, a disk made bigger in virt-manager, an install onto a big
//! drive) it can grow in place, mounted: the backup GPT moves to the disk's
//! new end, the partition takes the free space, the kernel is told, and ext4
//! grows online. init runs this at every boot (`--boot`: quiet when there's
//! nothing to do); the agent or the person can run it any time.

use std::fs;
use std::process::{Command, Stdio};

type R<T> = Result<T, String>;

/// Leave at least this much (sectors) unused before growing: not worth it.
const MIN_GROWTH: u64 = 64 * 2048;
/// The backup GPT at the disk's end (33 sectors), and a little alignment.
const GPT_TAIL: u64 = 2048;

pub fn main(args: &[&str]) -> R<u8> {
    match args {
        ["grow"] => grow(false),
        ["grow", "--boot"] => grow(true),
        _ => Err("usage: asta disk grow".into()),
    }
}

fn sectors(path: &str) -> R<u64> {
    fs::read_to_string(path).map_err(|e| format!("{}: {}", path, e))?.trim().parse().map_err(|_bad| format!("{}: not a number", path))
}

fn run(program: &str, args: &[&str], input: Option<&str>) -> R<()> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::piped()).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().map_err(|e| format!("{}: {}", program, e))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        use std::io::Write;
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("{}: {}", program, e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{} {}: {}", program, args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// A partition's size in sectors, as the partition table on disk says now
/// (sfdisk -d: "/dev/vda3 : start=..., size=..., ...").
fn sectors_from_table(dev: &str, part_dev: &str) -> R<u64> {
    let out = Command::new("/usr/bin/sfdisk").args(["-d", dev]).stdin(Stdio::null()).output().map_err(|e| format!("sfdisk: {}", e))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.split_whitespace().next() == Some(part_dev)).ok_or_else(|| format!("{} isn't in the partition table", part_dev))?;
    line.split(',').find_map(|f| f.trim().strip_prefix("size=")).and_then(|v| v.trim().parse().ok()).ok_or_else(|| "no size in the partition table".to_string())
}

/// The partition mounted on /persist (vda3, nvme0n1p3...), if it's Asta's
/// root partition (GPT name asta-root). Only the one in use: a live system
/// (/persist in RAM) never touches an installed disk it happens to see.
fn root_partition() -> Option<String> {
    let info = fs::read_to_string("/proc/self/mountinfo").ok()?;
    // "36 25 254:3 / /persist rw,relatime - ext4 /dev/vda3 rw"
    let source = info.lines().find_map(|l| {
        let (left, right) = l.split_once(" - ")?;
        let mut f = left.split(' ');
        (f.nth(4)? == "/persist").then_some(())?;
        let mut r = right.split(' ');
        (r.next()? == "ext4").then_some(())?;
        r.next()?.strip_prefix("/dev/").map(str::to_string)
    })?;
    let uevent = fs::read_to_string(format!("/sys/class/block/{}/uevent", source)).ok()?;
    (uevent.lines().any(|l| l == "PARTNAME=asta-root") && uevent.lines().any(|l| l == "DEVTYPE=partition")).then_some(source)
}

fn grow(at_boot: bool) -> R<u8> {
    let Some(part) = root_partition() else {
        if at_boot {
            return Ok(0);
        }
        return Err("/persist isn't on an Asta root partition (asta-root): nothing to grow".into());
    };
    let real = fs::canonicalize(format!("/sys/class/block/{}", part)).map_err(|e| e.to_string())?;
    let disk_dir = real.parent().ok_or("no disk for the root partition")?.to_path_buf();
    let disk = disk_dir.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or("no disk name")?;
    let disk_size = sectors(&format!("{}/size", disk_dir.display()))?;
    let start = sectors(&format!("/sys/class/block/{}/start", part))?;
    let size = sectors(&format!("/sys/class/block/{}/size", part))?;
    let number = sectors(&format!("/sys/class/block/{}/partition", part))?;
    // Only the last partition can grow in place.
    let later = fs::read_dir(&disk_dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter(|e| e.path().join("partition").exists())
        .any(|e| sectors(&format!("{}/start", e.path().display())).unwrap_or(0) > start);
    if later {
        if at_boot {
            return Ok(0);
        }
        return Err(format!("/dev/{} isn't the last partition on /dev/{}, so it can't grow in place", part, disk));
    }
    let end = start.saturating_add(size);
    let free = disk_size.saturating_sub(end).saturating_sub(GPT_TAIL);
    if free < MIN_GROWTH {
        if !at_boot {
            println!("/dev/{} already fills /dev/{} ({} MiB)", part, disk, size >> 11);
        }
        return Ok(0);
    }
    let dev = format!("/dev/{}", disk);
    println!("growing /dev/{} from {} MiB to fill /dev/{} ({} MiB more)", part, size >> 11, disk, free >> 11);
    // The backup GPT to the disk's (new) end, then the partition to the end.
    run("/usr/bin/sfdisk", &["-q", "--relocate", "gpt-bak-std", &dev], None)?;
    run("/usr/bin/sfdisk", &["-q", "--no-reread", "--no-tell-kernel", "--force", "-N", &number.to_string(), &dev], Some(", +\n"))?;
    // Tell the kernel the new size (the partition is mounted: no re-read).
    // sfdisk counts the disk's logical sectors (4096 bytes on some NVMe
    // drives); sysfs always counts 512-byte ones.
    let logical = sectors(&format!("{}/queue/logical_block_size", disk_dir.display())).unwrap_or(512);
    let new_size = sectors_from_table(&dev, &format!("/dev/{}", part))?;
    let disk_file = fs::File::open(&dev).map_err(|e| format!("{}: {}", dev, e))?;
    let bytes = |n: u64, unit: u64| i64::try_from(n.saturating_mul(unit)).map_err(|_big| "partition too big".to_string());
    asta_sys::resize_partition(std::os::fd::AsFd::as_fd(&disk_file), i32::try_from(number).map_err(|e| e.to_string())?, bytes(start, 512)?, bytes(new_size, logical)?)
        .map_err(|e| format!("telling the kernel /dev/{}'s new size: {}", part, e))?;
    run("/usr/bin/resize2fs", &[&format!("/dev/{}", part)], None)?;
    let now = sectors(&format!("/sys/class/block/{}/size", part)).unwrap_or(size);
    println!("/dev/{} is now {} MiB", part, now >> 11);
    Ok(0)
}
