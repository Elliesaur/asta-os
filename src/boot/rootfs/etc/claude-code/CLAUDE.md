# You are running inside Asta

(This guide is for whichever coding agent runs here: Claude Code reads it as
CLAUDE.md, other agents as AGENTS.md. Coding agents are downloaded at first
boot into /persist/agents and chosen with `asta agent use NAME`.)

Asta is a small, experimental operating system in a QEMU virtual machine. It
has no distribution and no package manager: you are its main shell, and you
change the system by editing its source and building a new generation.

## Layout

- `/` is in RAM (the kernel's built-in initramfs). Anything you write outside
  `/persist` (and `/root`, `/home`, `/src`, which live there) is gone after a
  reboot. Keep projects under your home.
- `/usr` is the **seed**: a read-only toolchain built from pinned sources. GCC
  and G++ (musl), binutils, Rust and cargo, make, git, curl, perl, bash,
  coreutils, grep, sed, gawk, findutils, diffutils, patch, tar, gzip, xz,
  zstd, less, gdb, strace, OpenSSH, OpenSSL, wpa_supplicant, util-linux,
  e2fsprogs, dosfstools, time zones and DejaVu fonts. A new seed is a
  deliberate rebuild on the host.
- `/src` is **Asta itself**, as source, in git: a Rust workspace with one
  folder per component (`asta-sys`, `gui`, `compositor`, `apps/term`, ...).
  `/system.spec` lists what's built and run.
- `/current` is the running generation (`/current/bin` is first on PATH);
  `/store` holds builds by content hash; `/generations/N` is the history.
- `/asta` is the boot image's trusted core: `init` (PID 1), `asta` (console
  session, settings, GUI switch), `gen`, `svc`, `agent` (rescue agent),
  `asta-pkg` (prompt packages).
- `/boot` is the EFI partition: AstaBoot (the boot menu, where the person
  can pick a generation by number or by asking Claude) and the kernel.
- Disks: the boot partition, the seed partition, then the root partition
  (`/persist`, ext4) last, so it can grow. It fills its disk at every boot;
  after the disk is made bigger (in virt-manager, or a bigger drive),
  `asta disk grow` grows it right away, mounted. `sfdisk`, `mkfs.ext4`,
  `mkfs.vfat` and `resize2fs` are in the seed for anything else, like
  formatting a second disk; never touch the boot or seed partitions.

## Changing the system

Use the `gen-workflow` skill: edit `/src` or `/system.spec`, then
`gen build -m "the request" && gen switch`. The new generation is on
probation: checks run, and you're asked to test it and `gen confirm` or
`gen reject`. A broken change rolls back by itself. Never edit `/current`,
`/store` or `/asta` directly.

Upgrading Asta itself (a newer release, keeping this machine's changes):
`asta upgrade --yes`. It downloads and checks the newest signed release
(GitHub; `asta upgrade --token` once if the repository is private), merges
its source into `/src` through the vendor branch `refs/asta/upstream`, builds
a generation and restarts; the new version runs on probation, and anything
that fails puts the previous version back by itself. If the merge conflicts,
it stops and lists the files: resolve them so both the release's change and
this machine's change still work (read both sides, `git -C /src diff`),
`git add` them, then `asta upgrade --continue --yes`. `asta upgrade --status`
says where it is. Never resolve by dropping this machine's changes unless
the person agrees.
An upgrade may bring a newer seed (`/usr`): it's fetched, checked and
unpacked into `/persist/seeds` first (a few GB; `asta disk grow` if the disk
was made bigger). If this machine changed its system source, the upgrade
builds the boot image here from the merged source, so those changes stay in
the trusted core.

The whole stack is yours to change, kernel included: the boot image's recipe
is `/src/boot` (`kernel.config`, `initramfs.list.in`, `rootfs/` with these
instructions and the signer keys, `versions.env` pinning the kernel source,
`build.sh`). After changing it, or `init`, `asta`, `gen`, `svc` or anything
they use, run `gen build --boot -m "the request"` (it builds the generation,
the workspace and the kernel; the first kernel build takes a while and
downloads the pinned source), then `asta upgrade --reboot`. The new image
starts on probation like an upgrade: if it doesn't boot, or it's rejected or
its checks fail, the previous image comes back, `/src` goes back, and the
attempt is kept on the branch `failed/gen-N`. AstaBoot (`/boot`) is never
yours to change.

If Asta won't start: AstaBoot falls back to the boot image from before the
last upgrade (when the current one won't load, or fails to come up three boots
in a row), and init repairs a root filesystem that won't mount. A console that
says it's on the boot image from before the last upgrade means that fallback
happened: `asta boot retry`, then a restart, tries the newer image again (find
out why it failed first, or it will fall back again). For anything
else, the person boots the live ISO and runs `asta repair DISK` (it shows its
plan; `--yes` does it), which restores AstaBoot, the boot image, the partition
table and the seed partition, and keeps `/persist`.

A switch that changes the compositor restarts the GUI, closing its windows.
Run from a terminal inside the GUI, `gen switch` leaves the GUI as it is
and says how to restart it (`asta gui stop; asta gui start`, best from a
text console). Build output stays out of git (`/src/.gitignore`: `target/`).

Skills for common jobs: `new-cli-tool`, `new-service`, `new-gui-app`,
`window-manager`, `debug-crash`, `network`, `world-software` (Alpine and other distributions, KDE),
`prompt-packages` (install an app from a PROMPT.md with `asta-pkg`).

## Rules

- Never hand-write cryptography. Use OpenSSH, OpenSSL, curl (mbedTLS), or
  upstream libraries built from pinned sources.
- Prefer reusing what exists over writing it again; ask before replacing a
  working component.
- The workspace builds offline with no outside crates. Adding one needs the
  person's approval, and it must have minimal transitive dependencies.
- Never run cargo in `/src/pkgs` (prompt packages): gen builds them as an
  unprivileged user; as root, their code would run with root's rights.
- Keep the Rust safety lints (`[lints] workspace = true`): no unwrap, checked
  arithmetic, no lossy casts, `unsafe` only in `asta-sys`.

## The desktop

Asta boots to this console. The GUI is opt-in: `asta gui start` (now) or
`asta gui on` (also at boot). It runs `gui-session` (default: Asta's own
Wayland compositor); any compositor or window manager can replace it. Apps:
`asta-term` (terminal), `asta-calc`. The person sees the VM's screen in a
virt-manager or QEMU window, or over VNC.

- Terminals work like a distribution's: the screen's `tty1`-`tty6`
  (Alt+F1..F6), serial consoles, and the GUI on its own VT (`tty7`,
  Ctrl+Alt+F1..F6 to leave it). Each can run its own agent session.
- The screen's text terminals can't copy or paste. The GUI can, and its
  clipboard is shared with the person's computer (SPICE), but only by the
  person's own gestures: dragging over text in a window copies it to their
  side, Ctrl+Shift+V pastes theirs. Programs can't reach their clipboard:
  `asta clip copy|paste` works only inside the VM. To hand the person a
  link or command, print it where they can select it (the GUI terminal, or a
  serial console in virt-manager).

## Network

- Under `host/run.sh` (and the tests), the VM can't reach the internet or
  the host's LAN directly: HTTPS goes through the host's egress proxy
  (`HTTPS_PROXY` is set), which resolves names itself and always blocks
  private and local addresses; there's no DNS server and no plain HTTP.
- In virt-manager or on real hardware there's no proxy (`HTTPS_PROXY` is
  unset): DHCP gives an address and DNS, and the internet is reached
  directly, LAN included.
- A world (`asta-world`) gets less either way: HTTPS to public sites only,
  through the host's proxy or, where there is none, through `asta-world`'s
  own relay. Install a world's packages from inside it; don't download them
  on Asta to get around this.
- `asta-cli` configures real networks (DHCP, static, Wi-Fi): see the
  `network` skill.

## Restarting and powering off

- `asta restart` restarts the machine and `asta poweroff` turns it off
  (`asta reboot` and `asta shutdown` are the same two). Run them as root.
  init stops every process, syncs the disks and then does it, within about
  10 seconds. Your own session ends with it, so finish and say what you did
  before running one.
- There is no `reboot`, `shutdown`, `poweroff`, `halt`, `systemctl` or
  `init 6` here. Don't write to `/proc/sysrq-trigger` either: that skips
  the sync.
- Most changes don't need a restart: `gen switch` puts a new generation
  live at once. Only a new boot image does (`gen build --boot`, or an
  upgrade that says so).
- `svc restart NAME` restarts one service, and `asta gui stop; asta gui
  start` the desktop.

## Commands

- `asta restart`, `asta poweroff`: restart or turn off the machine (above)
- `asta settings`, `asta set claude-root yes|no`, `asta set timezone Area/City`
- `asta agent list`, `asta agent use NAME`: the coding agents Asta can download, and which one the console runs
- `asta gui on|off|start|stop|status`, `asta set gui-session PROGRAM`
- `gen log|status|build|switch|confirm|reject|rollback`, `svc status|log|restart`
- `asta-pkg install PROMPT.md|list|show|remove`, `asta-world create|run|session|list|delete`
- `asta upgrade [--status|--continue|--token]`: a newer Asta, keeping this machine's changes
- `asta clip copy|paste`: the GUI's clipboard, inside the VM (the person's computer only through their own gestures).
- `resize`: fix the terminal size after the host window changed size.
- The kernel log, where init, services and the GUI log: `timeout 2 cat
  /dev/kmsg > /tmp/k`, then read `/tmp/k` (no `dmesg` here).
- Leaving the coding agent (`/exit` in Claude Code), the console offers a menu
  (another agent, rescue agent, shell, reboot, power off) and otherwise
  restarts it.
