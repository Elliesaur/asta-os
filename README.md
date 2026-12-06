<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/astaos-logo.svg">
    <img src="docs/astaos-logo-light-bg.svg" alt="AstaOS" width="420">
  </picture>
</p>

# AstaOS

AstaOS, or Asta for short, is an experiment. Its goal is to show that an
operating system a coding agent can rebuild from the inside can be built on
Linux without the long dependency chains that invite supply-chain attacks.

You change Asta by asking a coding agent: Claude Code, Codex, opencode or Crush,
chosen at first boot. The agent edits the system's source, which is on the
machine, and rebuilds it, kernel included. Each change runs on probation. If it
fails its checks or never starts, the previous version comes back by itself.

Asta runs in a virtual machine (QEMU/KVM). It takes signed upgrades without
losing the changes made on it. It is built from pinned source: its own programs
depend only on the Rust standard library, and nothing is fetched from a language
registry. Software from other
distributions, a browser for example, runs in a box beside the system and is
never part of it.

![Asta's desktop with its own terminal beside Ladybird, Firefox and Dolphin](docs/images/desktop.png)

*Asta's own compositor and terminal, with Ladybird, Firefox and Dolphin running
from worlds beside it.*

The name comes from Malcolm's daemon in Philip Pullman's *The Book of Dust*.
Asta was built with the help of a coding agent.

## Dependencies

Asta has 49 third-party components and fetches nothing from a language
registry. Its own programs are Rust and depend only on the standard library.

| | Count | What |
| --- | --- | --- |
| Upstream source packages in the seed (`/usr`) | 47 | the toolchain (GCC, binutils, musl, Rust...), shell and core tools, git, curl, OpenSSH, OpenSSL, Mbed TLS, perl, filesystem tools, Wi-Fi, time zones, CA certificates, fonts: listed in `seed/sources.txt` |
| The Linux kernel | 1 | pinned in `src/boot/versions.env` |
| Vendored source | 0 | none |
| Packages from crates.io, PyPI, npm or any other registry | 0 | `src/Cargo.lock` lists only Asta's own 17 packages, and nothing in the seed fetches any. The Rust standard library has a few crates of its own; they come inside the Rust toolchain's release |

Every component is pinned to a version and a SHA-256, checked before anything is
unpacked. Everything is built from source except the Rust toolchain, which is
the Rust project's own prebuilt release, pinned by hash like the rest. The
licences are in [THIRD_PARTY.md](THIRD_PARTY.md).

A pinned hash means every build uses exactly the files fetched when the pin was
made. Where upstream signs its releases, `seed/fetch.sh` also checks that
signature against the signer's key in `seed/keys`: 43 of the 47 seed sources,
each of bash's 20 official patches, and the kernel. The other four publish no
signature and rest on their hash alone: Mbed TLS, perl, the DejaVu fonts and
the CA bundle.

A signature only helps if the key really is the project's. Of the 39 keys, 27
have a fingerprint published by the project or its host, 10 were found only on a
weaker source, and 2 (dosfstools, elfutils) could not be confirmed at all.
`seed/keys/README` lists each one.

A good signature shows the file is the one upstream released. It doesn't show
the release was free of flaws, and the builds haven't been shown to be
reproducible bit for bit.

All of this is about the system itself, which has no packages. Software you
add from a distribution is a different matter: a world (`asta-world`) installs
Alpine's or Debian's packages with their own package manager, checked by that
distribution's signatures and not by hashes pinned here. Only the root image a
world starts from is pinned. A Firefox world is about a gigabyte and several
hundred packages. What Asta does about them is keep them in a box beside the
system: a world has its own namespaces, reaches the network only over HTTPS to
public sites, gets the display socket and nothing else of the screen, and runs
its GUI programs as an ordinary user. A world's desktop that is made to own the
screen is the exception, and is trusted as much as Asta itself.

What a running VM depends on:

- To boot and run, nothing outside its own disk. The host needs a hypervisor
  with UEFI firmware, such as QEMU/KVM with OVMF under virt-manager.
- Downloaded when first used, each pinned by SHA-256:
  - one coding agent from its vendor, chosen at first boot (or none);
  - an Alpine Linux root filesystem, if you create a world.
- Online services: the coding agent's own provider. Optionally OpenRouter for
  the rescue agent and the boot chat, and GitHub for `asta upgrade` and
  `asta remote`. kernel.org, the first time Asta rebuilds its own kernel.

## Contents

- [Quick start](#quick-start-virt-manager)
- [Using Asta](#using-asta)
- [Changing the system](#changing-the-system)
- [Upgrading](#upgrading)
- [When it won't start](#when-it-wont-start)
- [Building Asta](#building-asta)
- [The seed](#the-seed)
- [Publishing](#publishing)
- [Prior art](#prior-art)
- [Licences](#licences)
- [Layout](#layout)

## Quick start (virt-manager)

1. Get the disk image, `asta.qcow2`: download a published one, or
   [build it](#building-asta).
2. In virt-manager, choose New VM > Import existing disk image and pick the
   file. Set the OS to "Generic Linux", with 4 GB RAM and 2 CPUs. Tick
   "Customize configuration before install" and set Firmware to UEFI without
   Secure Boot (the plain `OVMF_CODE` one, not `secboot`). If you built Asta
   yourself, `host/make-vm.sh` makes this VM for you, with sound and clipboard
   sharing set up.
3. First boot asks three questions on the VM's screen: which coding agent to
   download, whether it runs as root, and your time zone.
4. Sign in to the agent. To copy and paste, use View > Consoles > Serial 1 and
   press Enter there, or use the GUI's terminal (`asta gui start`).

Then ask the agent for what you want.

The live ISO (`asta.iso`) boots the same way, from a CD or a USB stick, and
installs with `asta install /dev/vda`.

## Using Asta

- **Terminals.** The coding agent starts on the main console: the screen, or
  the serial port when that's the console. Every other terminal waits for
  Enter: `tty1` to `tty6` (Alt+F1 to F6) and each serial console. Leaving the
  agent restarts it. `m` opens a menu with another agent, the rescue agent, a
  root shell, restart and power off.
- **Coding agents.** They are downloaded at first boot and never built into the
  images. Each is pinned to a version and SHA-256 in `/etc/asta/agents.conf`.
  `asta agent list` shows them and `asta agent use NAME` switches. Each signs
  in its own way. opencode and Crush can use OpenRouter, so no single vendor is
  required. The seed has no ripgrep, because it would bring 54 crates. Claude
  Code carries its own, and everything else uses GNU grep.
- **The GUI.** `asta gui start` starts it, and `asta gui on` starts it at every
  boot. It is a small Wayland compositor with Asta's own toolkit, on its own
  terminal. Ctrl+Alt+F1 to F6 go to the text terminals and Alt+F7 comes back.
  It has a terminal (`asta-term`) and a calculator. Windows snap: drag one by
  its title bar to the left or right edge for that half of the screen, or to
  the top edge to fill it, and drag it away to get its size back.
  Ctrl+Alt+Left, Right, Up and Down do the same from the keyboard. A
  double-click on a title bar, or Ctrl+Alt+M, also fills the screen, and
  Ctrl+Alt+F does it without a frame.

  Doom runs on it too: doomgeneric with Freedoom's game data, as a window on
  Asta's desktop with sound. It isn't in this repository. Ask the coding agent
  for it and it builds one in an Alpine world.

  ![Doom (Freedoom) in an Asta window](docs/images/doom.png)
- **Clipboard.** In the GUI terminal, dragging selects and copies, and
  Ctrl+Shift+V pastes. Under virt-manager the clipboard is shared with your
  computer through SPICE, but only on your own clicks and keys. A program in the
  VM can't read or replace your clipboard. From a shell, use
  `asta clip copy|paste`.
- **Sound.** `asta play FILE.wav` plays a file and `--tone` plays a test tone.
  In virt-manager, sound comes through the SPICE viewer. If virt-manager's own
  window stays silent, open the VM with `remote-viewer "$(virsh domdisplay asta)"`
  instead, which plays the same sound.
- **Restart and power off.** `asta restart` and `asta poweroff`, as root. init
  stops everything, syncs the disks and then does it.
- **Disk space.** The root partition (`/persist`) is last on the disk and grows
  to fill it at every boot. After making the VM's disk bigger, `asta disk grow`
  grows it at once.
- **Settings.** `asta set claude-root yes|no`, `asta set timezone Area/City`
  and `asta settings`. `asta-cli` sets up the network: DHCP, static or Wi-Fi.
- **Rescue agent.** `a` in the console menu starts a root agent with its own
  model, for when the coding agent is what's broken.
- **Boot menu (AstaBoot).** It lists the confirmed generations. Enter boots the
  current one and a number boots that one. Anything else is a request in words,
  such as "boot the one before the clock app", which a model turns into a
  generation.
- **Worlds.** `asta-world create alpine NAME`, then
  `asta-world run NAME -- apk add ...`, runs Alpine's software in its own
  namespaces. `asta-world create debian NAME` makes a Debian one, for
  software that ships as a `.deb` or needs glibc (`apt` works in it).
  Nothing updates a world by itself: `asta-world upgrade` runs each
  distribution's own upgrade.
  A world's only network is HTTPS to public sites. Add `--user` to run a
  program as an ordinary user of the world and not its root, as a browser
  should be. The kernel has seccomp and Landlock, so Firefox's and
  Ladybird's seccomp sandboxing is on (checked: every helper process runs
  under a filter). User namespaces are off, so the layer of Firefox's
  sandbox that needs them is not. Its GUI programs can reach the screen
  three ways:
  - **A window on Asta's desktop** (`asta-world run NAME --gui -- firefox`).
    The world gets only the display socket. Firefox, Ladybird, Dolphin, foot
    and kitty have been run this way, with their menus. A program that draws
    its own title bar gets no second one from Asta.
  - **A whole desktop in one Asta window** (`asta-world run NAME --gui -- sway`,
    or `cage firefox` for a single app with nothing around it). Still only
    the socket, and it opens filling the screen.
  - **A desktop that owns the screen** (`asta-world session`). That world sees
    every key and can show Asta's own programs, the coding agent's terminal
    included, so it is trusted as much as Asta itself. If it exits three times
    in a row, Asta's own desktop starts in its place.

  ![KDE Plasma from an Alpine world, with Asta's terminal beside Konsole](docs/images/plasma-world.png)

  *KDE Plasma from an Alpine world owning the screen. Asta's terminal is on the
  left and Plasma's Konsole on the right: the same kernel, two systems.*

## Changing the system

`/src` is Asta itself, as source in git. `/system.spec` lists what's built and
run. The coding agent changes them, then runs:

```bash
gen build -m "what was asked" && gen switch
```

Only what changed is rebuilt, and the switch is atomic. The new generation is on
probation: its checks run, and you or a second agent session `gen confirm` or
`gen reject` it. A broken one rolls back by itself, `/src` included.

The kernel can change too. The boot image's recipe is in `/src/boot`: the kernel
config, the initramfs list, the root files and the pinned kernel source. This

```bash
gen build --boot -m "what was asked" && asta upgrade --reboot
```

builds the kernel and the trusted core (init, `asta`, `gen`, `svc`) in the VM and
boots them on probation. If the new image doesn't start or isn't kept, the
previous one comes back and so does `/src`. The attempt is kept on the branch
`failed/gen-N`.

Prompt packages: `asta-pkg install PROMPT.md` makes an app from a description.
An agent writes it in a sandbox, root checks it by rule, and a second agent
session approves the exact change. The app always runs as an unprivileged user.

Your own remote: `asta remote set https://github.com/you/my-asta.git` pushes
`/src`, with every change and generation tag, to a repository of yours after
each confirmed generation. `asta remote restore URL` takes that history onto a
fresh install.

## Upgrading

```bash
asta upgrade
```

An installed Asta upgrades in place and keeps everything made on it: files,
settings, the coding agents and the changes to `/src`.

1. It downloads the newest release, `asta-update-vN` on GitHub, and checks its
   signature and every file's hash. While the repository is private it asks
   once for a read-only token.
2. If the release needs a newer seed, it fetches and checks that too, and
   unpacks it to `/persist/seeds`.
3. It merges the new source into `/src`. Your commits stay. If they conflict,
   it stops, your coding agent resolves the conflicts, and
   `asta upgrade --continue` carries on.
4. It builds and restarts. If this machine changed its own system source, the
   boot image is built here from the merged source, so those changes stay in.

The new version runs on probation. If it doesn't start or its checks fail, the
previous version comes back by itself, on its own seed, with `/src` as it was.
`asta upgrade --status` shows where an upgrade is.

## When it won't start

Asta fixes what it can at boot:

- If the boot image can't be read or won't load, AstaBoot starts the one from
  before the last upgrade.
- If the boot image loads but never comes up, AstaBoot gives it three tries,
  then says so and starts the previous one. A try is spent when the kernel
  starts, and Asta gives the tries back each time it comes up. While the
  previous image is running, every console says so. To go back to the newer
  one, run `asta boot retry` and restart, or press `r` at AstaBoot's prompt.
- If the root filesystem won't mount, init runs `e2fsck` from the seed
  partition, then mounts it.
- If the link to the current generation is missing, Asta goes back to the
  newest confirmed generation.

The live ISO repairs the rest: AstaBoot deleted, no working boot image left, or
a damaged partition table or seed partition. Boot the ISO with the disk
attached:

```bash
asta repair /dev/vda
```

says what it would do, and `asta repair /dev/vda --yes` does it. It restores
both copies of the partition table, AstaBoot, the boot image and the seed
partition, then runs `e2fsck` on the root partition. It never formats the root
partition, so `/persist` keeps whatever `e2fsck` can save.

## Building Asta

Anyone can build Asta from this repository. Only installing packages needs
root.

### The build machine

- Linux on x86-64. Asta has been built and tested on Debian 13 and Ubuntu
  24.04. Fedora and Arch have the same packages.
- KVM makes the VM fast: `sudo usermod -aG kvm $USER`, then log in again.
  Without it QEMU emulates the CPU, which works but is several times slower.
- About 30 GB of free disk, 8 GB of RAM and a network connection. About 1.3 GB
  of sources are downloaded.
- Unprivileged user namespaces, for the seed build. On Ubuntu 23.10 and newer,
  AppArmor restricts them. Allow them with
  `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`, and add a file
  in `/etc/sysctl.d/` to keep the setting after a reboot.

### Packages

```bash
git clone https://github.com/Elliesaur/asta-os && cd asta-os
```

```bash
host/install-deps.sh
```

installs the packages with `sudo`, and Rust from [rustup](https://rustup.rs)
for your user with the `x86_64-unknown-linux-musl` and `x86_64-unknown-uefi`
targets. It then runs `host/preflight.sh`, which names any missing package for
your distribution. `host/install-deps.sh --print` only prints the list.

| Needed for | Debian / Ubuntu | Fedora | Arch |
| --- | --- | --- | --- |
| C and C++ compilers, make, static libc | `build-essential` | `gcc gcc-c++ make glibc-static` | `base-devel` |
| Building the kernel | `flex bison bc perl libelf-dev` | `flex bison bc perl elfutils-libelf-devel` | `flex bison bc perl libelf` |
| Building the seed (its own GCC) | `m4` | `m4 gawk` | `m4 gawk` |
| Host tools (keyproxy, egress proxy, tests) | `python3 iproute2` | `python3 iproute` | `python iproute2` |
| Downloads and archives | `curl ca-certificates xz-utils bzip2 zstd` | `curl ca-certificates xz bzip2 zstd` | `curl ca-certificates xz bzip2 zstd` |
| Checking upstream signatures | `gnupg` | `gnupg2` | `gnupg` |
| The source repository inside Asta | `git` | `git` | `git` |
| Disk images | `util-linux fdisk dosfstools mtools e2fsprogs` | `util-linux dosfstools mtools e2fsprogs` | `util-linux dosfstools mtools e2fsprogs` |
| The live ISO | `squashfs-tools xorriso` | `squashfs-tools xorriso` | `squashfs-tools libisoburn` |
| Running Asta | `qemu-system-x86 qemu-utils ovmf` | `qemu-system-x86-core qemu-img edk2-ovmf` | `qemu-system-x86 qemu-img edk2-ovmf` |

These are the build machine's tools, and none of them ends up in Asta. The
Fedora and Arch lists are the same packages under their own names and haven't
been tried on those systems.

### Build

1. The seed (see [below](#the-seed)). `seed/get.sh` downloads a signed,
   prebuilt one in minutes. `seed/build.sh` builds it from source, which takes
   1.5 to 2 hours on 4 cores or 45 minutes on 24, and resumes if interrupted.
2. The OS: kernel, programs, AstaBoot and the disk image (`out/asta.qcow2`).

   ```bash
   host/build.sh
   ```

3. A model key, which is optional. Asta's own agents (the rescue agent, the
   boot chat and the tests) use an [OpenRouter](https://openrouter.ai) key. With
   `host/run.sh` it stays on the host, where `host/keyproxy.py` uses it, so it
   never enters the VM:

   ```bash
   install -D -m 600 /dev/stdin ~/.config/asta/openrouter.key <<< "sk-or-..."
   ```

   Under virt-manager there is no key proxy. Asta asks for a key the first time
   it needs one and keeps it root-only inside the VM. The coding agent uses its
   own login, not this key.

### Run

In virt-manager:

```bash
host/make-vm.sh
```

makes a VM called `asta` from the built disk, defined by
`host/asta-libvirt.xml`. Start it from virt-manager. With `--iso` it uses the
live ISO and an empty disk to install onto. For another computer,
`host/desktop-kit.sh` makes `out/kit/` to copy over: the disk, the VM
definition, an `install.sh` and a checklist.

Or in your terminal:

```bash
host/run.sh
```

Your terminal becomes the VM's serial console. Quit with Ctrl-A then X.

- `--vnc` also shows the screen on VNC at 127.0.0.1:5900.
- `--fresh` starts over with a new disk.
- `--iso` boots the live ISO, which `host/build-iso.sh` makes.
- `--dev` boots the kernel without the disk.

`run.sh` boots your own copy of the disk, `out/asta-disk.qcow2`. After
`host/build.sh` it updates the OS and keeps your `/persist`.

Under `run.sh` the VM reaches the internet only through `host/egress.py`. That
allows HTTPS `CONNECT` to port 443, never to private or local addresses, and
logs every host in `~/.local/state/asta/egress.log`. To allow only some sites,
set `"network": "allowlist"` and `"egress_allow"` in
`~/.config/asta/keyproxy.json`. The key proxy has a model allowlist
(`host/keyproxy.py --allow MODEL`, `--list`) and a daily spending cap
(`daily_cap_usd` in `keyproxy.json`, default 2.0). Under virt-manager there is
neither, and the VM has ordinary networking. Worlds are still held to HTTPS on
port 443 to public addresses there: `asta-world` checks each connection itself,
with no log and no allowlist.

### Test

```bash
host/test.sh
```

boots the image several times and checks everything inside it. It takes about
10 minutes with KVM and about 2 hours without. The longer end-to-end tests:

| Test | What it covers |
| --- | --- |
| `host/test.sh upgrade` | an upgrade kept with a local commit preserved, tampered and older releases refused, a merge conflict resolved, a broken kernel falling back |
| `host/test.sh seed-upgrade` | an upgrade that brings a newer seed, a tampered seed refused, a fallback onto the previous seed |
| `host/test.sh local-boot` | `gen build --boot` in the VM, a rejected image rolled back, an upgrade that builds its own boot image |
| `host/test.sh recovery` | an installed Asta broken from the inside, one thing at a time (boot image, AstaBoot, partition table, seed, root filesystem). It must come back by itself, or after `asta repair` from the ISO. Needs `host/build-iso.sh` |
| `host/test.sh clipboard` | the GUI clipboard and the SPICE agent |
| `host/test.sh sound` | `asta play` through the VM's sound card |
| `host/test.sh world-direct` | a world's network without the egress proxy, as under virt-manager: `apk add` works, and local addresses, other ports and plain HTTP are refused. Needs the internet |
| `host/test.sh install` | the live ISO installs onto an empty disk, which then boots |

`host/test.sh all` runs the basic test and then every one of these.

Unit tests:

```bash
cd src && cargo clippy --all-targets && cargo test --target x86_64-unknown-linux-gnu
```

```bash
python3 host/tests/test_keyproxy.py && python3 host/tests/test_egress.py && seed/tests/test_get.sh
```

## The seed

The seed is Asta's read-only `/usr`: the 47 packages above, built from the
sources in `seed/sources.txt`, each checked against `seed/sources.sha256`. A
seed is named by a fingerprint of its recipes, so the same fingerprint means the
same seed.

```bash
seed/get.sh
```

downloads the signed seed for this checkout's fingerprint from GitHub and checks
it. It uses your `gh` login while the repository is private, and refuses
anything that would unpack past 8 GiB. Or build it:

```bash
seed/build.sh
```

`--clean` starts over. Sources download from the mirrors in `seed/mirrors.txt`
first, then from their own sites. The mirrors listed are AARNet's, in
Australia: anywhere else, put your region's mirrors in that file or set
`ASTA_MIRRORS=off`. A mirror only affects speed, since every file is checked
against its pinned hash.

## Publishing

This is for whoever holds the signing key, an `mldsa44-ed25519` key. Signing
needs OpenSSH 10.6 or newer, and `seed/host-keygen.sh` builds one if yours is
older.

A seed:

```bash
seed/build.sh --clean && host/test.sh
```

```bash
seed/cache.sh pack && seed/cache.sh sign ~/.ssh/asta_seed && seed/cache.sh publish-github
```

`publish-github` asks first. It publishes the seed's source tarballs as
`sources-<fingerprint>` before the seed itself, and keeps only the newest two
seed releases.

An update, once its seed is published:

```bash
host/build.sh && host/update-bundle.sh make && host/update-bundle.sh sign ~/.ssh/asta_seed && host/update-bundle.sh publish
```

Images for download: `host/release.sh` puts the disk image, the ISO, Asta's
source, every upstream source tarball and `SHA256SUMS` in `out/release/`.

## Prior art

The mechanisms here come from other systems. Asta applies them to changes made
by a coding agent.

- Generations: NixOS and Guix build each system change as a new generation and
  can go back to an earlier one.
- Confirm or revert: deploy-rs reverts a NixOS deployment that isn't confirmed
  in time. Asta's probation is the same idea.
- Counted trial boots: systemd's automatic boot assessment, Android's A/B
  updates and RAUC count boot attempts and fall back to the last good system.
  AstaBoot does this for the boot image.

## Licences

Asta's own code is under the MIT licence (`LICENSE`). Every other component
is listed with its licence in [THIRD_PARTY.md](THIRD_PARTY.md).

Every image carries the licence texts of what it contains, in `/asta/licenses`
for the boot image and `/usr/share/licenses` for the seed. The matching upstream
source is published next to every release. Claude Code is never in Asta's
images. It is downloaded at first boot, under Anthropic's terms. The coding
agents belong to their vendors, and Asta isn't affiliated with any of them.

## Layout

```
host/              build scripts, keyproxy, egress proxy, asta.py (run, test, preflight), tests
seed/              seed recipes, pinned sources, prebuilt-seed tools, tests
src/boot/          the boot image's recipe: build.sh, kernel.config, initramfs.list.in,
                   versions.env, rootfs/ (users, signer keys, the agents' instructions)
src/asta-sys/      raw system calls (all of Asta's unsafe code), sound, settings
src/init/          PID 1: mounts, terminals, the kernel log, power
src/asta/          console sessions, settings, GUI switch, installer, repair, upgrades,
                   remote, disk, clipboard, sound
src/gen/, src/svc/ generations and services
src/agent-core/    JSON, SSE, HTTP, Messages API client, tool loop
src/agent/         the native agent (rescue agent, boot chat, tests)
src/asta-cli/      network configuration (DHCP, static, Wi-Fi)
src/compositor/    the Wayland compositor (with the SPICE agent); src/wayland-wire/ its
                   protocol; src/gui/ the toolkit
src/apps/          asta-term, asta-calc (and prompt packages, as apps/NAME)
src/world/         worlds (Alpine) in namespaces
src/pkg/           asta-pkg: prompt packages
src/astaboot/      AstaBoot, the UEFI boot menu (its own workspace)
docs/              the Rust safety rules, images
```
