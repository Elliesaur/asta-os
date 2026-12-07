<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/astaos-logo.svg">
    <img src="docs/astaos-logo-light-bg.svg" alt="AstaOS" width="420">
  </picture>
</p>

# AstaOS

AstaOS, or Asta for short, is a Linux system that boots straight into a coding
agent. There is no login prompt, the system itself has no packages, and the
desktop is optional. You ask the agent for what you want, and it changes the
operating system to do it.

The agent is Claude Code, Codex, opencode or Crush, chosen at first boot. It
edits the system's source, which is on the machine, and rebuilds it, kernel
included. Each change runs on probation. If it fails its checks or never
starts, the previous version comes back by itself.

Asta is an experiment. Its goal is to show that a system like this can be built
on Linux without the long dependency chains that invite supply-chain attacks.
It is built from pinned source: its own programs depend only on the Rust
standard library, and nothing is fetched from a language registry. Software
from other distributions, a browser for example, runs in a box beside the
system and is never part of it.

Asta runs in a virtual machine (QEMU/KVM), and takes signed upgrades without
losing the changes made on it.

![Asta booting: AstaBoot's list of generations, then init, then the coding agent](docs/images/boot.gif)

*Eleven seconds from firmware to the agent: AstaBoot's list of generations,
init, then the coding agent's prompt.*

![The coding agent on Asta's console, answering a question about the system](docs/images/agent-console.png)

*What Asta boots to: the coding agent on the console, here asked what is
installed.*

The name comes from Malcolm's daemon in Philip Pullman's *The Book of Dust*.
Asta was built with the help of a coding agent.

## Quick start (virt-manager)

1. Get the disk image, `asta.qcow2`: download it from the
   [latest release](https://github.com/Elliesaur/asta-os/releases/latest), or
   [build it](docs/BUILDING.md).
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

## What it does

- **You boot into a coding agent.** It starts on the console, and it is how
  you use the system and how you change it. `/src` is Asta itself, in git, on the
  machine. The agent edits it and runs `gen build && gen switch`. Only what
  changed is rebuilt, the kernel included when asked.
- **Every change is on probation.** A new generation runs its checks and is
  confirmed or rejected. One that fails or never starts rolls back by itself,
  source included.
- **Signed upgrades keep your changes.** `asta upgrade` checks the release's
  signature, merges it into your `/src` and rebuilds.
- **It recovers.** AstaBoot counts boot attempts and falls back to the previous
  image. The live ISO's `asta repair` restores the rest.
- **Its own desktop.** A small Wayland compositor, toolkit and terminal
  (`asta gui start`), with window snapping, clipboard and sound.
- **Other software runs in worlds.** `asta-world` runs Alpine's or Debian's
  packages in their own namespaces, with HTTPS-only network. Firefox, Ladybird
  and Dolphin run as windows on Asta's desktop, or a whole desktop such as
  sway or KDE Plasma can take the screen.

![Asta's desktop with its own terminal beside Ladybird, Firefox and Dolphin](docs/images/desktop.png)

*Asta's own compositor and terminal, with Ladybird, Firefox and Dolphin running
from worlds beside it.*

![KDE Plasma from an Alpine world, with Asta's terminal beside Konsole](docs/images/plasma-world.png)

*KDE Plasma from an Alpine world owning the screen, with Asta's terminal on the
left.*

[Using Asta](docs/USING.md) covers all of it: terminals, agents, the GUI,
worlds, changing the system, upgrading and recovery.

## Dependencies

Asta has 49 third-party components and fetches nothing from a language
registry.

| | Count |
| --- | --- |
| Upstream source packages in the seed (`/usr`) | 47 |
| The Linux kernel | 1 |
| Vendored source | 0 |
| Packages from crates.io, PyPI, npm or any other registry | 0 |

Every one is pinned to a version and a SHA-256, and 43 of the 47 seed sources
and the kernel are also checked against upstream's signature. All of it is
built from source except the Rust toolchain, which is the Rust project's own
release. The builds haven't been shown to be reproducible bit for bit.

This is about the system itself, which has no packages. What you add in a
world comes from that distribution's package manager, on its signatures, and
stays in a box beside the system. A world's desktop that is made to own the
screen is the exception, and is trusted as much as Asta itself.

[What Asta depends on](docs/DEPENDENCIES.md) has the detail: what is signed,
how far each key could be confirmed, and what a running VM reaches.

## Building it

```bash
git clone https://github.com/Elliesaur/asta-os && cd asta-os
host/install-deps.sh    # build tools, with sudo
seed/get.sh             # the signed, prebuilt seed (or seed/build.sh, from source)
host/build.sh           # kernel, programs, AstaBoot, out/asta.qcow2
host/make-vm.sh         # a virt-manager VM called asta (or host/run.sh, in your terminal)
host/test.sh            # boots it and checks everything inside
```

[Building Asta](docs/BUILDING.md) has the requirements, the package list for
each distribution, the tests, the seed, publishing and the source layout.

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

## Documents

- [Using Asta](docs/USING.md)
- [Building Asta](docs/BUILDING.md)
- [What Asta depends on](docs/DEPENDENCIES.md)
- [The Rust safety rules](docs/RUST-SAFETY.md)
- [Third-party licences](THIRD_PARTY.md)
