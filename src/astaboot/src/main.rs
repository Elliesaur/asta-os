//! AstaBoot: Asta's boot menu, a UEFI program in front of the kernel.
//!
//! It lists the system's confirmed generations (from
//! `\EFI\asta\generations.txt`, which `gen` keeps up to date) and boots one by
//! passing `asta.gen=N` to the kernel (`\EFI\asta\linux.efi`). Enter boots the
//! current generation and a number boots that one. Anything else is a request in
//! words: AstaBoot boots the kernel with it (`asta.chat=<hex>`), and Asta's boot
//! chat, in Linux with a real network stack, asks a model which generation to
//! start. AstaBoot itself never touches the network.
//!
//! An upgrade (`asta upgrade`) leaves the new boot image next to the old
//! one, `\EFI\asta\linux.next.efi`, and `\EFI\asta\upgrade.txt` with a
//! number of tries. AstaBoot counts each attempt in that file (one byte,
//! written before it starts the new kernel) and boots it with
//! `asta.upgrade=N`; once no tries are left, or if the new image won't even
//! load, it boots the old one with `asta.upgrade-failed=1`. Linux finishes
//! or undoes the upgrade.
//!
//! If the boot image can't be read or won't load, AstaBoot starts the one
//! from before the last upgrade (`\EFI\asta\linux.prev.efi`) with
//! `asta.previous-image=1`, when there is one.
//!
//! Ordinary boots are counted too, for an image that loads and then never
//! comes up: `\EFI\asta\boot.txt` holds the tries left. AstaBoot takes one
//! as it hands over to the kernel (never while its own menu is up), and Asta
//! puts them back once it's running. With none left, AstaBoot says so and
//! starts the previous image; `r` at that prompt, or `asta boot retry` in
//! Asta, gives the newer image its tries back.
//!
//! On the live ISO (which has `\EFI\asta\live`) there are no generations:
//! AstaBoot boots the kernel with `asta.live=1`, so Asta runs live from the
//! ISO even on a machine that already has Asta installed.

#![no_std]
#![no_main]

extern crate alloc;

mod splash;
mod uefi;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use uefi::Firmware;

#[global_allocator]
static ALLOC: uefi::PoolAllocator = uefi::PoolAllocator;

#[panic_handler]
fn on_panic(_info: &core::panic::PanicInfo) -> ! {
    // Overflow checks and the like end here: never hang the boot.
    uefi::emergency_reset("\r\nAstaBoot stopped on an internal error; restarting in 10 s.\r\n")
}

const KERNEL: &str = "EFI/asta/linux.efi";
const GENERATIONS: &str = "EFI/asta/generations.txt";
const LIVE_MARKER: &str = "EFI/asta/live";
const UPGRADE: &str = "EFI/asta/upgrade.txt";
const NEXT_KERNEL: &str = "EFI/asta/linux.next.efi";
/// boot.txt is exactly "asta-boot 1 tries N\n"; the digit is at BOOT_TRIES_AT.
const BOOT_TRIES: &str = "EFI/asta/boot.txt";
const BOOT_TRIES_AT: usize = 18;
/// The boot image before the last upgrade, kept by `asta upgrade`.
const PREVIOUS_KERNEL: &str = "EFI/asta/linux.prev.efi";
/// upgrade.txt is exactly "asta-upgrade 1 generation NNNNNNNNNN tries N\n":
/// the tries digit is at this offset, the only byte AstaBoot ever writes.
const TRIES_AT: usize = 43;

/// A staged upgrade: the generation it boots into, and the tries left.
fn parse_upgrade(b: &[u8]) -> Option<(u32, u8)> {
    if b.len() != 45 || b.get(44) != Some(&b'\n') {
        return None;
    }
    let s = core::str::from_utf8(b).ok()?;
    let generation: u32 = s.strip_prefix("asta-upgrade 1 generation ")?.get(..10)?.parse().ok()?;
    if s.get(36..TRIES_AT)? != " tries " {
        return None;
    }
    let tries = b.get(TRIES_AT)?.checked_sub(b'0').filter(|t| *t <= 9)?;
    Some((generation, tries))
}
const AUTOBOOT_MS: u64 = 5000;

/// One line of generations.txt: "N<TAB>status<TAB>message".
struct Generation {
    number: u32,
    message: String,
}

struct Menu {
    current: Option<u32>,
    gens: Vec<Generation>,
}

fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn parse_generations(text: &str) -> Menu {
    let mut menu = Menu { current: None, gens: Vec::new() };
    for line in text.lines().take(200) {
        let mut f = line.split('\t');
        match (f.next(), f.next(), f.next()) {
            (Some("current"), Some(n), _) => menu.current = n.trim().parse().ok(),
            (Some(n), Some("confirmed"), msg) => {
                if let Ok(number) = n.trim().parse() {
                    menu.gens.push(Generation { number, message: clean(msg.unwrap_or(""), 70) });
                }
            }
            _ => {}
        }
    }
    menu
}

/// # Safety
/// Called by the firmware, once, with its image handle and system table.
#[no_mangle]
pub unsafe extern "efiapi" fn efi_main(image: uefi::Handle, st: *mut uefi::SystemTable) -> uefi::Status {
    uefi::SYSTEM_TABLE.store(st, core::sync::atomic::Ordering::Release);
    // SAFETY: these are the values the firmware passed to efi_main.
    let fw = unsafe { Firmware::new(image, st) };
    fw.disable_watchdog();
    // The boot picture, on machines with a screen. Text carries on above it.
    let picture = fw.screen().and_then(splash::show);
    fw.print("\nAstaBoot\n");
    let kernel = match fw.read_file(KERNEL, 512 * 1024 * 1024) {
        Ok(k) => k,
        Err(e) => {
            fw.print(&format!("can't read the boot image ({}): {}\n", KERNEL, e));
            start_previous(&fw);
            fw.print(NO_IMAGE);
            fw.stall_ms(30_000);
            return 1;
        }
    };
    if fw.read_file(LIVE_MARKER, 4096).is_ok() {
        fw.print("Booting the live system...\n");
        let e = fw.chain_load(&kernel, "asta.live=1");
        fw.print(&format!("Couldn't boot: {}\n", e));
        fw.stall_ms(10_000);
        return 1;
    }
    if let Some((generation, tries)) = fw.read_file(UPGRADE, 256).ok().and_then(|b| parse_upgrade(&b)) {
        if let Some(left) = tries.checked_sub(1) {
            // Count the attempt before making it: if this boot never comes
            // back, the next one knows.
            match fw.write_at(UPGRADE, TRIES_AT as u64, &[b'0'.saturating_add(left)]) {
                Ok(()) => match fw.read_file(NEXT_KERNEL, 512 * 1024 * 1024) {
                    Ok(next) => {
                        fw.print(&format!("Starting the upgraded system ({} more tr{} after this).\n", left, if left == 1 { "y" } else { "ies" }));
                        let e = fw.chain_load(&next, &format!("asta.upgrade={}", generation));
                        fw.print(&format!("The upgraded system didn't start: {}\n", e));
                    }
                    Err(e) => fw.print(&format!("can't read the upgraded system: {}\n", e)),
                },
                Err(e) => fw.print(&format!("can't record the attempt ({}), so not trying the upgrade\n", e)),
            }
        }
        fw.print("Booting the previous version.\n");
        let e = fw.chain_load(&kernel, "asta.upgrade-failed=1");
        fw.print(&format!("Couldn't boot: {}\n", e));
        fw.stall_ms(10_000);
        return 1;
    }
    // The boot image loaded but never came up, three boots in a row: start
    // the previous one, unless there isn't one or the person asks for the
    // newer one again.
    if boot_tries(&fw) == Some(0) {
        if let Ok(previous) = fw.read_file(PREVIOUS_KERNEL, 512 * 1024 * 1024) {
            fw.print(&format!(
                "The newer boot image didn't come up in its last three tries.\nStarting the one from before the last upgrade in {} s. Press r to try the newer one again.\n",
                AUTOBOOT_MS / 1000
            ));
            let key = fw.read_key_with(AUTOBOOT_MS, &mut |ms| {
                if let Some(p) = &picture {
                    if ms % 30 == 0 {
                        p.tick(ms);
                    }
                }
            });
            if matches!(key, Some('r' | 'R')) {
                give_tries_back(&fw);
                fw.print("Trying the newer boot image again.\n");
            } else {
                let e = fw.chain_load(&previous, "asta.previous-image=1");
                fw.print(&format!("It didn't start either: {}\n", e));
            }
        }
    }
    let menu = parse_generations(&String::from_utf8_lossy(&fw.read_file(GENERATIONS, 64 * 1024).unwrap_or_default()));
    show(&fw, &menu);
    if menu.gens.len() > 1 {
        fw.print(&format!("Enter boots the current generation; a number boots that one; or say what you want.\nBooting in {} s (press a key to stay)... ", AUTOBOOT_MS / 1000));
    } else {
        fw.print(&format!("Booting in {} s (press a key to stay)... ", AUTOBOOT_MS / 1000));
    }
    let waited = fw.read_key_with(AUTOBOOT_MS, &mut |ms| {
        if let Some(p) = &picture {
            if ms % 30 == 0 {
                p.tick(ms);
            }
        }
    });
    let Some(first) = waited else {
        fw.print("\n");
        boot(&fw, &kernel, None);
        return 1;
    };
    fw.print("\n");
    let mut pending = Some(first);
    loop {
        let line = read_line(&fw, pending.take());
        let line = line.trim();
        if line.is_empty() {
            boot(&fw, &kernel, None);
            continue;
        }
        if let Ok(n) = line.parse::<u32>() {
            if menu.gens.iter().any(|g| g.number == n) {
                boot(&fw, &kernel, Some(n));
            } else {
                fw.print(&format!("No confirmed generation {}.\n", n));
            }
            continue;
        }
        // Words: hand them to Asta's boot chat, which runs once Linux is up.
        fw.print("Asking about that once Asta has started its network: the chat continues on Asta's console.\n");
        let cmdline = format!("asta.chat={}", hex(line));
        take_try(&fw);
        let e = fw.chain_load(&kernel, &cmdline);
        fw.print(&format!("Couldn't boot: {}\n", e));
        show(&fw, &menu);
    }
}

/// Text as lowercase hex (a kernel command line can't carry spaces or quotes
/// safely), at most 200 bytes of it.
fn hex(s: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::new();
    for b in s.bytes().take(200) {
        out.push(char::from(DIGITS.get(usize::from(b >> 4)).copied().unwrap_or(b'0')));
        out.push(char::from(DIGITS.get(usize::from(b & 15)).copied().unwrap_or(b'0')));
    }
    out
}

fn show(fw: &Firmware, menu: &Menu) {
    if menu.gens.is_empty() {
        return;
    }
    fw.print("Generations:\n");
    for g in menu.gens.iter().rev().take(20) {
        let mark = if Some(g.number) == menu.current { "*" } else { " " };
        fw.print(&format!(" {}{:>3}  {}\n", mark, g.number, g.message));
    }
}

/// A line from the keyboard (or serial console), echoed, with backspace.
fn read_line(fw: &Firmware, first: Option<char>) -> String {
    fw.print("> ");
    let mut line = String::new();
    let mut next = first;
    loop {
        let c = match next.take() {
            Some(c) => c,
            None => match fw.read_key(3_600_000) {
                Some(c) => c,
                None => continue,
            },
        };
        match c {
            '\r' | '\n' => {
                fw.print("\n");
                return line;
            }
            '\u{8}' | '\u{7f}' => {
                if line.pop().is_some() {
                    fw.print("\u{8} \u{8}");
                }
            }
            c if !c.is_control() && line.chars().count() < 500 => {
                line.push(c);
                fw.print(c.encode_utf8(&mut [0u8; 4]));
            }
            _ => {}
        }
    }
}

/// The tries left for this boot image, when Asta keeps count (boot.txt).
fn boot_tries(fw: &Firmware) -> Option<u8> {
    let b = fw.read_file(BOOT_TRIES, 64).ok()?;
    if b.len() != 20 || b.get(..BOOT_TRIES_AT)? != b"asta-boot 1 tries " || b.get(19) != Some(&b'\n') {
        return None;
    }
    b.get(BOOT_TRIES_AT)?.checked_sub(b'0').filter(|t| *t <= 9)
}

const NO_IMAGE: &str = "No boot image starts. Boot the Asta ISO and run: asta repair DISK\n";

/// Start the boot image from before the last upgrade. Returns only when
/// there isn't one or it won't load either.
fn start_previous(fw: &Firmware) {
    match fw.read_file(PREVIOUS_KERNEL, 512 * 1024 * 1024) {
        Ok(previous) => {
            fw.print("Starting the boot image from before the last upgrade.\n");
            let e = fw.chain_load(&previous, "asta.previous-image=1");
            fw.print(&format!("It didn't start either: {}\n", e));
        }
        Err(_none) => fw.print("There's no earlier boot image to fall back to.\n"),
    }
}

fn boot(fw: &Firmware, kernel: &[u8], generation: Option<u32>) {
    let cmdline = match generation {
        Some(n) => {
            fw.print(&format!("Booting generation {}...\n", n));
            format!("asta.gen={}", n)
        }
        None => {
            fw.print("Booting...\n");
            String::new()
        }
    };
    take_try(fw);
    let e = fw.chain_load(kernel, &cmdline);
    fw.print(&format!("Couldn't boot: {}\n", e));
    start_previous(fw);
    fw.print(NO_IMAGE);
}

/// One try fewer for the boot image, as AstaBoot hands over to it. Asta puts
/// the tries back once it's up; a machine switched off at AstaBoot's own menu
/// never gets here, so that costs nothing.
fn take_try(fw: &Firmware) {
    if let Some(left) = boot_tries(fw).and_then(|t| t.checked_sub(1)) {
        let _ = fw.write_at(BOOT_TRIES, BOOT_TRIES_AT as u64, &[b'0'.saturating_add(left)]);
    }
}

/// All three tries again, when the person asks to try the newer image.
fn give_tries_back(fw: &Firmware) {
    if boot_tries(fw).is_some() {
        let _ = fw.write_at(BOOT_TRIES, BOOT_TRIES_AT as u64, b"3");
    }
}
