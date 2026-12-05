# Third-party software

Asta's own code is under the MIT licence (see `LICENSE`). Everything below is
other people's work, under its own licence. Asta is not affiliated with or
endorsed by Anthropic, OpenRouter, id Software or any project listed here.

## In this repository

| Path | What | Licence |
| --- | --- | --- |
| `src/apps/doom/engine/` | [doomgeneric](https://github.com/ozkl/doomgeneric) (id Software's Doom source), commit in `UPSTREAM` | GPL-2.0 |

## Built from source by the build scripts (not in this repository)

The build downloads these at the versions pinned in `seed/sources.txt` and
`src/boot/versions.env`, checks each against `seed/sources.sha256`, and builds
them. They end up in the seed (Asta's `/usr`), the kernel, the disk image and
the live ISO.

| Component | Licence |
| --- | --- |
| Linux kernel | GPL-2.0 |
| GCC, binutils, GMP, MPFR, MPC | GPL-3.0 / LGPL-3.0 (GCC runtime libraries: GPL-3.0 with the GCC Runtime Library Exception) |
| musl | MIT |
| bash, coreutils, grep, sed, gawk, findutils, diffutils, patch, tar, gzip, make, m4, bison, cpio, bc, gdb, less | GPL-3.0 (less: GPL-3.0 or the Less licence) |
| flex | BSD-2-Clause style (flex licence) |
| xz | 0BSD / public domain (liblzma) and GPL for some tools |
| zstd | BSD-3-Clause (or GPL-2.0) |
| zlib | zlib licence |
| ncurses | MIT-style (X11) |
| Mbed TLS | Apache-2.0 |
| OpenSSL | Apache-2.0 |
| OpenSSH | BSD-style (OpenSSH licence) |
| curl | curl licence (MIT-style) |
| Git | GPL-2.0 |
| expat | MIT |
| strace | LGPL-2.1+ |
| util-linux, e2fsprogs, dosfstools | GPL-2.0 (some libraries LGPL / BSD) |
| perl | GPL-1.0+ or Artistic |
| Rust toolchain | MIT / Apache-2.0 |
| libnl | LGPL-2.1 |
| elfutils (libelf only) | GPL-2.0-or-later or LGPL-3.0-or-later |
| wpa_supplicant | BSD-3-Clause |
| tz database (code and data) | public domain (parts BSD-3-Clause) |
| Mozilla CA certificate bundle (via curl) | MPL-2.0 |
| DejaVu fonts | Bitstream Vera / public domain |

Asta's own Rust programs use no outside crates.

## Downloaded at run time, not shipped

| What | Licence |
| --- | --- |
| Coding agents chosen at first boot (Claude Code and others; see the registry in `src/boot/rootfs/etc/asta/agents.conf`) | each its own terms; Claude Code is proprietary (Anthropic's terms) and is never included in Asta's images |
| Freedoom (asta-doom's default game data) | BSD-3-Clause |
| Alpine Linux root filesystems and packages (asta-world) | Alpine's package licences |

## Licence texts and source, with the binaries

Every image carries the licences of what it contains: `/asta/licenses` for
the boot image (the kernel, and Asta's programs with the musl and Rust
standard library code linked into them), `/usr/share/licenses` for the seed
(collected from each project's pinned source by `host/licenses.py`, when
`seed/cache.sh pack` packs a seed or an image is built).

The matching source of the GPL software is published next to the binaries:

- seed releases (`seed-<fp>`) and update releases (`asta-update-vN`):
  `seed/cache.sh publish-sources` makes `sources-<fp>`, every upstream
  tarball the seed and the kernel were built from, checked against its
  pinned hash; publishing a seed does it first, and an update can't be
  published without it;
- disk images and ISOs: `host/release.sh` puts the same tarballs, with the
  images, Asta's source and SHA256SUMS, in `out/release/`.

Claude Code is never among them: it's Anthropic's, downloaded at first boot.
