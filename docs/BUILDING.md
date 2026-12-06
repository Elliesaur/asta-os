# Building Asta

- [The build machine](#the-build-machine)
- [Packages](#packages)
- [Build](#build)
- [Run](#run)
- [Test](#test)
- [The seed](#the-seed)
- [Publishing](#publishing)
- [Layout](#layout)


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

The seed is Asta's read-only `/usr`: 47 packages
([what they are](DEPENDENCIES.md)), built from the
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
src/world/         worlds (Alpine, Debian) in namespaces
src/pkg/           asta-pkg: prompt packages
src/astaboot/      AstaBoot, the UEFI boot menu (its own workspace)
docs/              using, building, dependencies, the Rust safety rules, images
```

[Back to the README](../README.md)
